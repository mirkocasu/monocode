use super::{
    Event, Inbox, avatar, document,
    extras::failed_check,
    ui::{
        COPIED, COPIED_POP, action, action_icon, error, icon_action, icon_action_with, message,
        plain_action, provider_mark, relative_time, sentence,
    },
};
use crate::{
    theme::*,
    ui::{Feedback, icon, icon_button},
};
use gpui::{
    Animation, AnimationExt, AnyElement, ClipboardItem, Context, Div, Entity, Focusable,
    FontWeight, Hsla, ListAlignment, ListState, Pixels, Role, SharedString, Window, canvas, div,
    list, prelude::*, px, rgb,
};
use monocode_core::{
    inbox::{self as model, Details, Item, ItemStatus, Provider, Thread},
    session_groups::WorkItem,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::PathBuf,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Summary,
    Code,
    Checks,
}

/// A conversation linked to a work item: all the Inbox keeps of the store's
/// sessions.
pub(super) struct Linked {
    pub(super) id: i64,
    pub(super) title: String,
    pub(super) work: WorkItem,
}

/// The documents of one thread, parsed away from the UI thread.
#[derive(Default)]
pub(super) struct ParsedThread {
    pub(super) body: Option<document::Parsed>,
    pub(super) comments: HashMap<String, (u64, document::Parsed)>,
}

pub(super) fn body_key(body: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

pub(super) struct State {
    pub(super) tab: Tab,
    pub(super) details: Option<Details>,
    pub(super) thread: Option<Thread>,
    pub(super) generation: u64,
    pub(super) loading: bool,
    pub(super) stale: bool,
    pub(super) error: Option<String>,
    pub(super) thread_error: Option<String>,
    pub(super) copied_link: Feedback<String>,
    pub(super) document: Option<Entity<document::InboxDocument>>,
    pub(super) documents: HashMap<String, (u64, Entity<document::InboxDocument>)>,
    pub(super) summary_scroll: ListState,
    pub(super) summary_width: std::rc::Rc<std::cell::Cell<Pixels>>,
    pub(super) activity: Vec<Activity>,
    pub(super) activity_revision: u64,
    pub(super) summary_rows: RefCell<SummaryRows>,
    pub(super) expanded_comments: HashSet<String>,
}

fn review_label(state: &str) -> String {
    match state.trim().to_uppercase().as_str() {
        "APPROVED" => "Approved".into(),
        "CHANGES_REQUESTED" => "Changes requested".into(),
        "COMMENTED" => "Commented".into(),
        "DISMISSED" => "Dismissed".into(),
        "PENDING" => "Pending".into(),
        "REVIEW_REQUIRED" => "Review required".into(),
        _ => state.replace('_', " ").to_lowercase(),
    }
}

pub(super) fn review_event(comment: &model::Comment) -> bool {
    comment.kind == "review" && comment.body.trim().is_empty() && comment.replies.is_empty()
}
#[derive(Clone)]
pub(super) enum Activity {
    /// Index into the thread's comments.
    Comment(usize),
    Commits(Vec<model::Commit>),
}
#[derive(Default)]
pub(super) struct SummaryRows {
    revision: u64,
    discussion: bool,
    keys: Vec<SharedString>,
}
fn timeline_event(name: &str, action: &str, time: &str) -> Div {
    div()
        .h(px(20.))
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(12.))
        .text_color(content(0.5))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(content(1.))
                .child(if name.is_empty() {
                    "ghost".to_owned()
                } else {
                    name.to_owned()
                }),
        )
        .child(action.to_owned())
        .when(!time.is_empty(), |d| {
            d.child("·").child(relative_time(time))
        })
}

pub(super) fn status_color(item: &Item) -> Hsla {
    match item.status() {
        ItemStatus::Merged => rgb(0xa78bfa).into(),
        ItemStatus::Closed => rgb(crate::ui::DANGER).into(),
        ItemStatus::Draft => content(0.4),
        ItemStatus::Open => rgb(0x4ade80).into(),
    }
}
pub(super) fn status_icon(item: &Item) -> &'static str {
    if item.kind == "pr" {
        "git-pull-request"
    } else if item.status() == ItemStatus::Closed {
        "check-circle"
    } else {
        "circle-dot"
    }
}
pub(super) fn attention_label(reason: &str) -> String {
    let reason = reason.trim().to_lowercase();
    match reason.as_str() {
        "assigned" => "Assigned to you",
        "mentioned" | "directly_addressed" => "Mentioned you",
        "review_requested" => "Review requested",
        "review_submitted" => "Review submitted",
        "approval_required" => "Approval required",
        "build_failed" => "Pipeline failed",
        "unmergeable" => "Cannot be merged",
        "merge_train_removed" => "Removed from merge train",
        "member_access_requested" => "Access requested",
        "marked" => "Added to your to-dos",
        _ => {
            return reason
                .split('_')
                .filter(|word| !word.is_empty())
                .enumerate()
                .map(|(ix, word)| {
                    if ix == 0 {
                        let mut chars = word.chars();
                        chars
                            .next()
                            .map(|c| c.to_uppercase().to_string() + chars.as_str())
                            .unwrap_or_default()
                    } else {
                        word.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    .into()
}

pub(super) fn label_badge(label: &model::Label, compact: bool) -> Div {
    let color = crate::theme::parse_hex(&label.color);
    div()
        .max_w(px(if compact { 80. } else { 200. }))
        .rounded(px(3.))
        .px(px(6.))
        .py(px(1.))
        .flex()
        .items_center()
        .gap(px(4.))
        .bg(content(0.08))
        .text_size(px(if compact { 10. } else { 11. }))
        .text_color(content(0.5))
        .when_some(color, |d, color| {
            d.child(div().size(px(6.)).rounded_full().bg(rgb(color)))
        })
        .child(div().min_w_0().truncate().child(label.name.clone()))
}

#[derive(Clone, Copy)]
enum CommentStyle {
    Plain,
    Timeline,
    Reply,
}

impl Inbox {
    pub(super) fn copy_link(&mut self, url: String, cx: &mut Context<Self>) {
        if url.is_empty() {
            return;
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
        self.detail.copied_link.flash(
            url,
            Duration::from_secs(2),
            |this| &mut this.detail.copied_link,
            cx,
        );
    }

    /// Drops the detail pane's state and invalidates its in-flight requests.
    pub(super) fn reset_detail(&mut self, cx: &mut Context<Self>) {
        self.detail.generation += 1;
        self.detail.loading = false;
        self.detail.error = None;
        self.detail.summary_scroll = ListState::new(0, ListAlignment::Top, px(200.));
        self.detail.activity.clear();
        self.detail.activity_revision += 1;
        self.detail.summary_rows = Default::default();
        self.detail.tab = Tab::Summary;
        self.extras.diff_truncated = None;
        self.extras.request += 1;
        self.extras
            .diff_view
            .update(cx, |view, cx| view.set_files(vec![], cx));
        self.extras.checks = None;
        self.extras.loading = false;
        self.extras.error = None;
        self.detail.details = None;
        self.detail.thread = None;
        self.detail.document = None;
        self.detail.documents.clear();
        self.actions.reply = None;
        self.actions.post_error = None;
        self.detail.thread_error = None;
        self.detail.expanded_comments.clear();
        self.actions.merge_action = "merge".into();
        self.actions.confirm_action = None;
        self.actions.error = None;
        self.actions.notice = None;
        self.actions.action_menu = false;
        self.actions
            .comment
            .update(cx, |input, cx| input.set_text(String::new(), cx));
    }

    pub(super) fn load_detail(&mut self, clear: bool, cx: &mut Context<Self>) {
        let Some(item) = self.item() else {
            return;
        };
        self.detail.generation += 1;
        let generation = self.detail.generation;
        self.detail.stale |=
            clear || self.detail.error.is_some() || self.detail.thread_error.is_some();
        self.detail.error = None;
        self.detail.thread_error = None;
        if clear {
            self.detail.document = None;
            self.detail.documents.clear();
        }
        if !crate::outside::live(cx) {
            return;
        }
        self.detail.loading = true;
        let service = self.service.clone();
        let cwd = self.document_cwd();
        let known_body = self
            .detail
            .details
            .as_ref()
            .filter(|_| self.detail.document.is_some())
            .map(|old| body_key(&old.body));
        let known_comments: HashMap<String, u64> = self
            .detail
            .documents
            .iter()
            .map(|(id, (key, _))| (id.clone(), *key))
            .collect();
        let task = cx.background_executor().spawn(async move {
            let details = service.details(&item);
            let thread = service.thread(&item);
            let mut parsed = ParsedThread::default();
            if let Ok(details) = &details
                && known_body != Some(body_key(&details.body))
            {
                parsed.body = Some(document::Parsed::new(&details.body, &cwd));
            }
            if let Ok(thread) = &thread {
                for comment in thread
                    .comments
                    .iter()
                    .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                {
                    let key = body_key(&comment.body);
                    if known_comments.get(&comment.id) != Some(&key) {
                        parsed.comments.insert(
                            comment.id.clone(),
                            (key, document::Parsed::new(&comment.body, &cwd)),
                        );
                    }
                }
            }
            (details, thread, parsed)
        });
        cx.spawn(async move |this, cx| {
            let (details, thread, parsed) = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.detail.generation == generation {
                    this.detail_loaded(details, thread, parsed, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn detail_loaded(
        &mut self,
        details: Result<Details, String>,
        thread: Result<Thread, String>,
        mut parsed: ParsedThread,
        cx: &mut Context<Self>,
    ) {
        self.detail.loading = false;
        if !std::mem::take(&mut self.detail.stale)
            && matches!((&details, &self.detail.details), (Ok(new), Some(old)) if new == old)
            && matches!((&thread, &self.detail.thread), (Ok(new), Some(old)) if new == old)
        {
            return;
        }
        let data_dir = self.service.data_dir.clone();
        let inbox = cx.weak_entity();
        match details {
            Ok(details) => {
                if let Some(rows) = parsed.body.take() {
                    self.detail.document = Some(cx.new(|cx| {
                        document::InboxDocument::from_parsed_linked(
                            rows,
                            data_dir.clone(),
                            inbox.clone(),
                            cx,
                        )
                    }));
                }
                self.detail.details = Some(details);
            }
            Err(error) => self.detail.error = Some(error),
        }
        match thread {
            Ok(thread) => {
                let mut documents = HashMap::new();
                for comment in thread
                    .comments
                    .iter()
                    .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                {
                    let entry = match parsed.comments.remove(&comment.id) {
                        Some((key, rows)) => (
                            key,
                            cx.new(|cx| {
                                document::InboxDocument::from_parsed_linked(
                                    rows,
                                    data_dir.clone(),
                                    inbox.clone(),
                                    cx,
                                )
                            }),
                        ),
                        None => match self.detail.documents.remove(&comment.id) {
                            Some(kept) => kept,
                            None => continue,
                        },
                    };
                    documents.insert(comment.id.clone(), entry);
                }
                self.detail.documents = documents;
                self.detail.thread = Some(thread);
                self.rebuild_activity();
            }
            Err(error) => self.detail.thread_error = Some(error),
        }
        self.detail.summary_scroll.remeasure();
        cx.notify();
    }

    pub(super) fn document_cwd(&self) -> PathBuf {
        self.item()
            .filter(|item| !item.project_path.is_empty())
            .map(|item| PathBuf::from(item.project_path))
            .unwrap_or_else(|| self.actions.start_project.clone())
    }
    pub(super) fn start(&mut self, cx: &mut Context<Self>) {
        if let Some(mut item) = self.item() {
            if item.project_path.is_empty() {
                item.project_path = self.actions.start_project.to_string_lossy().into_owned();
            }
            let body = self
                .detail
                .details
                .as_ref()
                .map(|d| d.body.as_str())
                .unwrap_or("");
            let discussion = self
                .detail
                .thread
                .iter()
                .flat_map(|thread| &thread.comments)
                .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                .map(|comment| format!("{}: {}", comment.author, comment.body))
                .collect::<Vec<_>>()
                .join("\n\n");
            let prompt = item.prompt(&format!("{body}\n\n{discussion}"), false);
            cx.emit(Event::StartSession {
                item: Box::new(item),
                prompt,
            });
        }
    }

    /// A refetch in the background keeps the details on screen, and the button live.
    pub(super) fn can_start(&self) -> bool {
        self.detail.details.is_some()
    }

    pub(super) fn related_sessions(&self, item: &Item) -> Vec<&Linked> {
        let work_item = item.work_item();
        self.list
            .linked
            .iter()
            .filter(|linked| {
                let work = &linked.work;
                (!work.url.is_empty() && work.url == work_item.url)
                    || (work.kind == work_item.kind
                        && work.number == work_item.number
                        && work.repo.eq_ignore_ascii_case(&work_item.repo))
            })
            .collect()
    }

    pub(super) fn detail_view(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.item() else {
            // A link can be loading or have failed with no row to show yet.
            return div()
                .size_full()
                .flex()
                .flex_col()
                .when_some(self.link_notice_view(cx), |d, notice| d.child(notice))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(12.))
                        .child(icon("inbox", 24.).text_color(content(0.3)))
                        .child(message("Select an inbox item").text_size(px(13.))),
                )
                .into_any_element();
        };
        let is_pr = item.kind == "pr";
        let details = self.detail.details.clone().unwrap_or_default();
        let assignees = item
            .assignees
            .iter()
            .filter(|person| {
                !person
                    .login
                    .trim()
                    .eq_ignore_ascii_case(details.author.trim())
            })
            .collect::<Vec<_>>();
        let base_ref = if details.base_ref_name.is_empty() {
            self.detail
                .thread
                .as_ref()
                .map(|t| t.base_ref_name.as_str())
                .unwrap_or("")
        } else {
            &details.base_ref_name
        };
        let head_ref = if details.head_ref_name.is_empty() {
            self.detail
                .thread
                .as_ref()
                .map(|t| t.head_ref_name.as_str())
                .unwrap_or("")
        } else {
            &details.head_ref_name
        };
        let title = div()
            .w_full()
            .flex_shrink_0()
            .border_b_1()
            .border_color(content(0.07))
            .child(
                div()
                    .w_full()
                    .px(px(12.))
                    .pt(px(20.))
                    .pb(px(if is_pr { 0. } else { 20. }))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .text_color(content(0.5))
                            .when(!self.list.back.is_empty(), |d| {
                                d.child(
                                    icon_action("inbox-back", "Back", "chevron-left")
                                        .h(px(20.))
                                        .px(px(4.))
                                        .on_click(cx.listener(|this, _, _, cx| this.go_back(cx))),
                                )
                            })
                            .child(provider_mark(item.provider))
                            .child(if is_pr {
                                sentence(item.provider.change_request())
                            } else {
                                "Issue".into()
                            })
                            .child(item.reference())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_color(status_color(&item))
                                    .child(
                                        icon(status_icon(&item), 14.)
                                            .text_color(status_color(&item)),
                                    )
                                    .child(item.status().label()),
                            )
                            .when(!item.attention_reason.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_color(accent_color())
                                        .child(attention_label(&item.attention_reason)),
                                )
                            })
                            .child(div().min_w_0().truncate().child(
                                if item.team_name.is_empty() {
                                    item.repo.clone()
                                } else {
                                    item.team_name.clone()
                                },
                            )),
                    )
                    .child(
                        div()
                            .line_clamp(2)
                            .text_size(px(20.))
                            .line_height(px(25.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(content(1.))
                            .child(item.title.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .overflow_hidden()
                            .text_size(px(12.))
                            .text_color(content(0.5))
                            .when(!details.author.is_empty(), |d| {
                                d.child(avatar::person(
                                    item.provider,
                                    &details.author,
                                    &details.author_avatar_url,
                                    16.,
                                    window,
                                    cx,
                                ))
                            })
                            .when(!assignees.is_empty(), |d| {
                                d.child("·").children(assignees.iter().map(|person| {
                                    avatar::person(
                                        item.provider,
                                        &person.login,
                                        &person.avatar_url,
                                        16.,
                                        window,
                                        cx,
                                    )
                                }))
                            })
                            .when(
                                item.assignees.is_empty() && !item.provider.is_tracker(),
                                |d| d.child("·").child("Unassigned"),
                            )
                            .when(!item.created_at.is_empty(), |d| {
                                d.child("·")
                                    .child(format!("Created {}", relative_time(&item.created_at)))
                            })
                            .when(!item.updated_at.is_empty(), |d| {
                                d.child("·")
                                    .child(format!("Updated {}", relative_time(&item.updated_at)))
                            })
                            .when(!base_ref.is_empty() && !head_ref.is_empty(), |d| {
                                let branch = head_ref.to_owned();
                                d.child("·").child(
                                    div()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .child(icon("git-compare", 12.).text_color(content(0.5)))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .child(format!("{base_ref} ← {head_ref}")),
                                        )
                                        .child(
                                            icon_button(
                                                "inbox-copy-branch",
                                                "Copy branch name",
                                                "response-copy",
                                            )
                                            .size(px(18.))
                                            .on_click(
                                                move |_, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(branch.clone()),
                                                    )
                                                },
                                            ),
                                        ),
                                )
                            })
                            .when(!details.review_decision.is_empty(), |d| {
                                d.child("·").child(review_label(&details.review_decision))
                            }),
                    )
                    .when(!self.related_sessions(&item).is_empty(), |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .overflow_hidden()
                                .child(icon("message-multiple", 14.).text_color(content(0.45)))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(content(0.45))
                                        .child("Related threads"),
                                )
                                .children(self.related_sessions(&item).into_iter().map(
                                    |session| {
                                        let id = session.id;
                                        action(format!("inbox-session-{id}"), session.title.clone())
                                            .h(px(24.))
                                            .bg(content(0.05))
                                            .max_w(px(256.))
                                            .truncate()
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.emit(Event::OpenSession(id))
                                            }))
                                    },
                                )),
                        )
                    })
                    .child(
                        div()
                            .pt(px(2.))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .when(!is_pr, |d| {
                                d.child(
                                    action("inbox-send-agent", "Open in new session")
                                        .px(px(12.))
                                        .bg(content(1.))
                                        .text_color(shell_fill())
                                        .font_weight(FontWeight::MEDIUM)
                                        .when(!self.can_start(), |d| d.opacity(0.4))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.can_start() {
                                                this.start(cx);
                                            }
                                        })),
                                )
                            })
                            .when(!is_pr && item.project_path.is_empty(), |d| {
                                d.child(
                                    icon_action(
                                        "inbox-choose-project",
                                        &self.project_label(
                                            &self.actions.start_project.to_string_lossy(),
                                            cx,
                                        ),
                                        "folder",
                                    )
                                    .relative()
                                    .border_1()
                                    .border_color(content(0.1))
                                    .child(icon("chevron-down", 12.))
                                    .child(self.actions.project_anchor.probe())
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.actions.project_picker =
                                                !this.actions.project_picker;
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .when(is_pr && item.provider == Provider::GitHub, |d| {
                                d.child(self.pr_actions(&item, cx))
                            })
                            .child(self.copy_link_button(&item, cx))
                            .child(
                                icon_action(
                                    "inbox-open-external",
                                    &format!(
                                        "{} {}",
                                        if is_pr { "Review on" } else { "Open in" },
                                        item.provider.label()
                                    ),
                                    "external-link",
                                )
                                .when(item.url.is_empty(), |d| d.opacity(0.4))
                                .on_click({
                                    let url = item.url.clone();
                                    move |_, _, cx| {
                                        if !url.is_empty() {
                                            cx.open_url(&url);
                                        }
                                    }
                                }),
                            ),
                    )
                    .when(is_pr, |d| {
                        d.child(
                            div()
                                .id("inbox-pr-tabs")
                                .role(Role::TabList)
                                .aria_label("Pull request details")
                                .h(px(36.))
                                .flex()
                                .items_stretch()
                                .gap(px(16.))
                                .children(
                                    [
                                        (Tab::Summary, "Summary"),
                                        (Tab::Code, "Code"),
                                        (Tab::Checks, "Checks"),
                                    ]
                                    .into_iter()
                                    .filter(|(tab, _)| {
                                        *tab != Tab::Checks || item.provider == Provider::GitHub
                                    })
                                    .map(|(tab, label)| {
                                        plain_action(format!("inbox-tab-{label}"), label)
                                            .role(Role::Tab)
                                            .h_full()
                                            .px_0()
                                            .rounded_none()
                                            .hover(|s| s.text_color(content(1.)))
                                            .when(self.detail.tab == tab, |d| {
                                                d.border_b_2()
                                                    .border_color(content(1.))
                                                    .text_color(content(1.))
                                            })
                                            .when(tab == Tab::Checks, |d| {
                                                let failed = self
                                                    .extras
                                                    .checks
                                                    .as_ref()
                                                    .map(|checks| {
                                                        checks
                                                            .checks
                                                            .iter()
                                                            .filter(|check| {
                                                                failed_check(&check.state)
                                                            })
                                                            .count()
                                                    })
                                                    .unwrap_or(0);
                                                d.when(failed > 0, |d| {
                                                    d.child(
                                                        icon("circle-x", 13.)
                                                            .text_color(rgb(crate::ui::DANGER)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(rgb(crate::ui::DANGER))
                                                            .child(failed.to_string()),
                                                    )
                                                })
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_tab(tab, cx)
                                            }))
                                    }),
                                ),
                        )
                    }),
            );
        let body = match self.detail.tab {
            Tab::Summary => self.summary_view(&item, window, cx),
            Tab::Code => self.diff_view(),
            Tab::Checks => self.checks_view(cx),
        };
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(title)
            .when_some(self.link_notice_view(cx), |d, notice| d.child(notice))
            .when_some(self.detail.error.clone(), |d, text| d.child(error(text)))
            .child(body)
            .into_any_element()
    }

    fn link_notice_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(match self.list.link_notice.as_ref()? {
            super::list::LinkNotice::Loading(label) => {
                message(format!("Opening {label}…")).into_any_element()
            }
            super::list::LinkNotice::Failed {
                url,
                message: reason,
            } => {
                let url = url.clone();
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(error(reason.clone())))
                    .child(
                        action("inbox-link-browser", "Open in browser")
                            .debug_selector(|| "inbox-link-browser".into())
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                    .child(
                        action("inbox-link-dismiss", "Dismiss").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.list.link_notice = None;
                                cx.notify();
                            },
                        )),
                    )
                    .into_any_element()
            }
        })
    }

    /// Copy link, which turns into a green tick reading "Copied link" for a
    /// moment once the address is on the clipboard.
    pub(super) fn copy_link_button(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let copied = self.detail.copied_link.press(&item.url);
        let url = item.url.clone();
        let on_click = cx.listener(move |this, _, _, cx| this.copy_link(url.clone(), cx));
        let button = match copied {
            Some(press) => icon_action_with(
                "inbox-copy-link",
                "Copied link",
                action_icon("check", COPIED).with_animation(
                    ("inbox-copied-tick", press),
                    Animation::new(COPIED_POP).with_easing(|t| 1. - (1. - t).powi(3)),
                    |svg, t| svg.size(px(14. * (0.5 + 0.5 * t))).opacity(t),
                ),
                COPIED,
            )
            .text_color(content(1.)),
            None => icon_action("inbox-copy-link", "Copy link", "response-copy")
                .when(item.url.is_empty(), |d| d.opacity(0.4)),
        };
        button.on_click(on_click).into_any_element()
    }

    fn comment_card(
        &self,
        item: &Item,
        comment: &model::Comment,
        style: CommentStyle,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let nested = matches!(style, CommentStyle::Reply);
        let timeline = matches!(style, CommentStyle::Timeline);
        let has_body = !comment.body.trim().is_empty();
        let has_replies = !nested && !comment.replies.is_empty();
        let author = if comment.author.is_empty() {
            "ghost"
        } else {
            &comment.author
        };
        let reply_id = if item.provider == Provider::Linear {
            comment.id.clone()
        } else if item.provider == Provider::GitHub {
            comment.thread_id.clone()
        } else {
            String::new()
        };
        let state = comment.state.trim().to_uppercase();
        let review_color = if state == "APPROVED" {
            rgb(0x4ade80).into()
        } else if state == "CHANGES_REQUESTED" {
            rgb(crate::ui::DANGER).into()
        } else {
            content(0.5)
        };
        let document = self
            .detail
            .documents
            .get(&comment.id)
            .map(|(_, document)| document.clone());
        let clamped = timeline
            && !self.detail.expanded_comments.contains(&comment.id)
            && (comment.body.len() > 1200 || comment.body.lines().count() > 12);
        let expandable =
            timeline && (comment.body.len() > 1200 || comment.body.lines().count() > 12);
        let header = div()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .text_size(px(12.))
            .text_color(content(0.5))
            .when(!nested, |d| {
                d.px(px(12.))
                    .py(px(if timeline { 6. } else { 8. }))
                    .min_h(px(if timeline { 36. } else { 0. }))
            })
            .when(!nested && (has_body || has_replies), |d| {
                d.border_b_1().border_color(content(0.07))
            })
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .child(if timeline {
                        div().child(author.to_string()).into_any_element()
                    } else {
                        avatar::person(
                            item.provider,
                            author,
                            &comment.author_avatar_url,
                            20.,
                            window,
                            cx,
                        )
                    }),
            )
            .when(!state.is_empty(), |d| {
                d.child("·")
                    .child(div().text_color(review_color).child(review_label(&state)))
            })
            .when(!comment.path.is_empty(), |d| {
                d.child("·").child(div().min_w_0().truncate().child(format!(
                        "{}{}",
                        comment.path,
                        comment
                            .line
                            .map(|line| format!(":{line}"))
                            .unwrap_or_default()
                    )))
            })
            .when(comment.resolved, |d| {
                d.child("·")
                    .child(div().text_color(rgb(0x4ade80)).child("Resolved"))
            })
            .when(!comment.created_at.is_empty(), |d| {
                d.child("·").child(
                    action(
                        format!("inbox-comment-time-{}", comment.id),
                        relative_time(&comment.created_at),
                    )
                    .h_auto()
                    .px_0()
                    .text_color(content(0.5))
                    .on_click({
                        let url = comment.url.clone();
                        move |_, _, cx| {
                            if !url.is_empty() {
                                cx.open_url(&url);
                            }
                        }
                    }),
                )
            })
            .when(!reply_id.is_empty(), |d| {
                let name = author.to_string();
                d.child("·").child(
                    action(format!("inbox-reply-{}", comment.id), "Reply")
                        .h_auto()
                        .px_0()
                        .text_color(content(0.5))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.actions.reply = Some((reply_id.clone(), name.clone()));
                            this.detail.summary_scroll.scroll_to_end();
                            window.focus(&this.actions.comment.focus_handle(cx), cx);
                            cx.notify();
                        })),
                )
            });
        div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .when(!nested, |d| {
                d.rounded(px(6.))
                    .border_1()
                    .border_color(content(0.1))
                    .bg(content(0.05))
                    .overflow_hidden()
            })
            .child(header)
            .when(has_body, |d| {
                d.child(
                    div()
                        .when(nested, |d| d.mt(px(8.)))
                        .when(!nested, |d| d.px(px(12.)).py(px(10.)))
                        .child(
                            div()
                                .id(format!("inbox-comment-body-{}", comment.id))
                                .w_full()
                                .when(clamped, |d| d.max_h(px(180.)).overflow_hidden())
                                .when_some(document, |d, document| {
                                    d.child(document::DocumentElement::new(
                                        document,
                                        if nested {
                                            width
                                        } else {
                                            (width - px(26.)).max(px(1.))
                                        },
                                        clamped.then_some(px(180.)),
                                    ))
                                }),
                        )
                        .when(expandable, |d| {
                            let id = comment.id.clone();
                            d.child(
                                action(
                                    format!("inbox-expand-comment-{}", comment.id),
                                    if clamped { "Show more" } else { "Show less" },
                                )
                                .mt(px(6.))
                                .h_auto()
                                .px_0()
                                .text_color(content(0.5))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if !this.detail.expanded_comments.remove(&id) {
                                            this.detail.expanded_comments.insert(id.clone());
                                        }
                                        this.detail.summary_scroll.remeasure();
                                        cx.notify();
                                    },
                                )),
                            )
                        }),
                )
            })
            .when(has_replies, |d| {
                d.child(
                    div()
                        .border_t_1()
                        .border_color(content(0.07))
                        .px(px(12.))
                        .children(comment.replies.iter().enumerate().map(|(ix, reply)| {
                            div()
                                .py(px(10.))
                                .when(ix > 0, |d| d.border_t_1().border_color(content(0.07)))
                                .child(self.comment_card(
                                    item,
                                    reply,
                                    CommentStyle::Reply,
                                    (width - px(26.)).max(px(1.)),
                                    window,
                                    cx,
                                ))
                        })),
                )
            })
            .into_any_element()
    }

    fn timeline_rail(&self, node: AnyElement, first: bool, last: bool, card: bool) -> Div {
        div()
            .w(px(20.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w(px(1.))
                    .h(px(if card { 8. } else { 0. }))
                    .flex_shrink_0()
                    .when(!first, |d| d.bg(content(0.1))),
            )
            .child(
                div()
                    .size(px(20.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(node),
            )
            .when(!last, |d| {
                d.child(div().w(px(1.)).flex_1().bg(content(0.1)))
            })
    }

    pub(super) fn rebuild_activity(&mut self) {
        self.detail.activity.clear();
        self.detail.activity_revision += 1;
        let Some(thread) = &self.detail.thread else {
            return;
        };
        let timeline = self
            .item()
            .is_some_and(|item| item.kind == "pr" && item.provider == Provider::GitHub);
        if timeline {
            let mut entries = thread
                .comments
                .iter()
                .enumerate()
                .map(|(ix, comment)| {
                    (
                        model::timestamp_ms(&comment.created_at),
                        Activity::Comment(ix),
                    )
                })
                .chain(thread.commits.iter().map(|commit| {
                    (
                        model::timestamp_ms(&commit.committed_date),
                        Activity::Commits(vec![commit.clone()]),
                    )
                }))
                .collect::<Vec<_>>();
            entries.sort_by_key(|(at, _)| *at);
            let mut groups: Vec<Activity> = Vec::new();
            for (_, entry) in entries {
                match entry {
                    Activity::Commits(mut commits) => {
                        if let Some(Activity::Commits(previous)) = groups.last_mut()
                            && previous
                                .last()
                                .is_some_and(|c| c.author == commits[0].author)
                        {
                            previous.append(&mut commits);
                            continue;
                        }
                        groups.push(Activity::Commits(commits));
                    }
                    entry => groups.push(entry),
                }
            }
            self.detail.activity = groups;
        } else {
            self.detail.activity = (0..thread.comments.len()).map(Activity::Comment).collect();
        }
        self.detail.summary_scroll.remeasure();
    }

    fn discussion_row(
        &self,
        item: &Item,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entry = self.detail.activity[ix].clone();
        let Some(thread) = &self.detail.thread else {
            return div().into_any_element();
        };
        let timeline = item.kind == "pr" && item.provider == Provider::GitHub;
        let width = self.summary_body_width();
        if !timeline {
            let Activity::Comment(comment) = entry else {
                unreachable!()
            };
            let comment = &thread.comments[comment];
            return div()
                .pb(px(if ix + 1 == self.detail.activity.len() {
                    0.
                } else {
                    8.
                }))
                .child(self.comment_card(item, comment, CommentStyle::Plain, width, window, cx))
                .into_any_element();
        }
        let first = ix == 0;
        let last = ix + 1 == self.detail.activity.len();
        let mut activity = Vec::new();
        match entry {
            Activity::Comment(comment) => {
                let comment = &thread.comments[comment];
                let event = review_event(comment);
                let state = comment.state.to_uppercase();
                let color = if state == "APPROVED" {
                    rgb(0x4ade80).into()
                } else if state == "CHANGES_REQUESTED" {
                    rgb(crate::ui::DANGER).into()
                } else {
                    content(0.45)
                };
                let node = if event {
                    icon(
                        if state == "APPROVED" {
                            "check-circle"
                        } else if state == "CHANGES_REQUESTED" {
                            "circle-x"
                        } else {
                            "message-multiple"
                        },
                        16.,
                    )
                    .text_color(color)
                    .into_any_element()
                } else {
                    avatar::image(
                        item.provider,
                        &comment.author,
                        &comment.author_avatar_url,
                        20.,
                        window,
                        cx,
                    )
                };
                let body = if event {
                    let verb = match state.as_str() {
                        "APPROVED" => "approved",
                        "CHANGES_REQUESTED" => "requested changes",
                        "DISMISSED" => "had a review dismissed",
                        _ => "reviewed",
                    };
                    timeline_event(&comment.author, verb, &comment.created_at).into_any_element()
                } else {
                    self.comment_card(
                        item,
                        comment,
                        CommentStyle::Timeline,
                        (width - px(32.)).max(px(1.)),
                        window,
                        cx,
                    )
                };
                activity.push(
                    div()
                        .min_w_0()
                        .flex()
                        .gap(px(12.))
                        .child(self.timeline_rail(node, first, last, !event))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .when(!last, |d| d.pb(px(12.)))
                                .child(body),
                        )
                        .into_any_element(),
                );
            }
            Activity::Commits(commits) => {
                let author = commits[0].author.clone();
                let time = commits
                    .last()
                    .map(|commit| commit.committed_date.clone())
                    .unwrap_or_default();
                let node = avatar::image(item.provider, &author, "", 20., window, cx);
                activity.push(
                    div()
                        .min_w_0()
                        .flex()
                        .gap(px(12.))
                        .child(self.timeline_rail(node, first, false, false))
                        .child(div().min_w_0().flex_1().pb(px(12.)).child(timeline_event(
                            &author,
                            &format!(
                                "added {}",
                                if commits.len() == 1 {
                                    "a commit".into()
                                } else {
                                    format!("{} commits", commits.len())
                                }
                            ),
                            &time,
                        )))
                        .into_any_element(),
                );
                let commit_count = commits.len();
                for (commit_ix, commit) in commits.into_iter().enumerate() {
                    let final_commit = last && commit_ix + 1 == commit_count;
                    let url = commit.url.clone();
                    activity.push(
                        div()
                            .min_w_0()
                            .flex()
                            .gap(px(12.))
                            .child(
                                div()
                                    .w(px(20.))
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .child(div().h(px(6.)).w(px(1.)).bg(content(0.1)))
                                    .child(
                                        div()
                                            .size(px(8.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(content(0.35)),
                                    )
                                    .when(!final_commit, |d| {
                                        d.child(div().w(px(1.)).flex_1().bg(content(0.1)))
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .when(!final_commit, |d| d.pb(px(12.)))
                                    .child(
                                        div()
                                            .id(format!("inbox-commit-{}", commit.oid))
                                            .role(Role::Button)
                                            .aria_label("Open commit")
                                            .h(px(20.))
                                            .flex()
                                            .items_center()
                                            .gap(px(12.))
                                            .text_size(px(12.))
                                            .cursor_pointer()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_color(content(0.7))
                                                    .child(commit.message_headline),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_family("monospace")
                                                    .text_color(content(0.35))
                                                    .child(
                                                        commit
                                                            .oid
                                                            .chars()
                                                            .take(7)
                                                            .collect::<String>(),
                                                    ),
                                            )
                                            .on_click(move |_, _, cx| {
                                                if !url.is_empty() {
                                                    cx.open_url(&url);
                                                }
                                            }),
                                    ),
                            )
                            .into_any_element(),
                    );
                }
            }
        }
        div()
            .min_w_0()
            .flex()
            .flex_col()
            .children(activity)
            .into_any_element()
    }

    fn discussion_heading(
        &self,
        item: &Item,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.detail.thread.as_ref()?;
        if thread.comments.is_empty() && thread.commits.is_empty() && !thread.truncated {
            return None;
        }
        let timeline = item.kind == "pr" && item.provider == Provider::GitHub;
        let count = thread
            .comments
            .iter()
            .filter(|comment| !(timeline && review_event(comment)))
            .map(|comment| 1 + comment.replies.len())
            .sum::<usize>();
        Some(
            div()
                .w_full()
                .flex_shrink_0()
                .border_t_1()
                .border_color(content(0.07))
                .pt(px(20.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(12.))
                        .text_color(content(0.5))
                        .child(div().text_color(content(0.7)).child(if timeline {
                            "Activity".into()
                        } else {
                            format!(
                                "{count} {}",
                                if count == 1 { "comment" } else { "comments" }
                            )
                        }))
                        .when(timeline, |d| {
                            d.child(format!(
                                "{count} {}{}",
                                if count == 1 { "comment" } else { "comments" },
                                if thread.commits.is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        " · {} {}",
                                        thread.commits.len(),
                                        if thread.commits.len() == 1 {
                                            "commit"
                                        } else {
                                            "commits"
                                        }
                                    )
                                }
                            ))
                        })
                        .when(thread.truncated, |d| {
                            d.child(format!(
                                "Latest comments · more on {}",
                                item.provider.label()
                            ))
                        }),
                )
                .when_some(self.detail.thread_error.clone(), |d, text| {
                    d.child(error(text))
                })
                .into_any_element(),
        )
    }

    fn summary_body_width(&self) -> Pixels {
        (self.detail.summary_width.get().min(px(1024.)) - px(24.)).max(px(1.))
    }

    pub(super) fn summary_view(
        &self,
        item: &Item,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let discussion = self.detail.thread.as_ref().is_some_and(|thread| {
            !thread.comments.is_empty() || !thread.commits.is_empty() || thread.truncated
        });
        let count = 2 + if discussion {
            1 + self.detail.activity.len()
        } else {
            0
        };
        let mut rows = self.detail.summary_rows.borrow_mut();
        if rows.keys.is_empty()
            || rows.revision != self.detail.activity_revision
            || rows.discussion != discussion
        {
            let mut keys: Vec<SharedString> = vec!["intro".into()];
            if discussion {
                keys.push("activity".into());
                keys.extend(self.detail.activity.iter().map(|activity| {
                    match activity {
                        Activity::Comment(comment) => format!(
                            "comment:{}",
                            self.detail
                                .thread
                                .as_ref()
                                .map_or("", |thread| thread.comments[*comment].id.as_str())
                        )
                        .into(),
                        Activity::Commits(commits) => format!("push:{}", commits[0].oid).into(),
                    }
                }));
            }
            keys.push("composer".into());
            // Retain unchanged prefix/suffix rows so refreshes preserve the
            // reader's item and pixel offset, including a focused composer.
            let prefix = rows
                .keys
                .iter()
                .zip(&keys)
                .take_while(|(old, new)| old == new)
                .count();
            let suffix = rows.keys[prefix..]
                .iter()
                .rev()
                .zip(keys[prefix..].iter().rev())
                .take_while(|(old, new)| old == new)
                .count();
            self.detail.summary_scroll.splice_focusable(
                prefix..rows.keys.len() - suffix,
                (prefix..keys.len() - suffix)
                    .map(|ix| (ix + 1 == count).then(|| self.actions.comment.focus_handle(cx))),
            );
            *rows = SummaryRows {
                revision: self.detail.activity_revision,
                discussion,
                keys,
            };
        }
        drop(rows);
        let width = self.detail.summary_width.clone();
        let entity = cx.entity();
        let item = item.clone();
        div()
            .id(format!("inbox-summary-{}", item.key()))
            .relative()
            .min_h_0()
            .min_w_0()
            .flex_1()
            .child(
                canvas(
                    move |bounds, _, _| {
                        width.set(bounds.size.width);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                list(self.detail.summary_scroll.clone(), move |ix, window, cx| {
                    entity.update(cx, |this, cx| {
                        this.summary_row(&item, ix, count, discussion, window, cx)
                    })
                })
                .size_full(),
            )
            .into_any_element()
    }

    fn summary_row(
        &self,
        item: &Item,
        ix: usize,
        count: usize,
        discussion: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let can_post =
            !self.actions.posting && !self.actions.comment.read(cx).text().trim().is_empty();
        let body = if ix == 0 {
            div()
                .pt(px(20.))
                .pb(px(20.))
                .flex()
                .flex_col()
                .gap(px(20.))
                .when(!item.labels.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(4.))
                            .children(item.labels.iter().map(|label| label_badge(label, false))),
                    )
                })
                .when(self.detail.loading && self.detail.details.is_none(), |d| {
                    d.child(message("Loading description…"))
                })
                .when(
                    self.detail
                        .details
                        .as_ref()
                        .is_some_and(|d| d.body.trim().is_empty()),
                    |d| {
                        d.child(
                            div()
                                .text_size(px(13.))
                                .text_color(content(0.45))
                                .child("No description"),
                        )
                    },
                )
                .when_some(self.detail.document.clone(), |d, document| {
                    d.child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .child(document::DocumentElement::new(
                                document,
                                self.summary_body_width(),
                                None,
                            )),
                    )
                })
                .when(self.detail.thread.is_none(), |d| {
                    d.when_some(self.detail.thread_error.clone(), |d, text| {
                        d.child(error(text))
                    })
                })
                .into_any_element()
        } else if ix + 1 == count {
            div()
                .pb(px(20.))
                .child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(content(0.07))
                        .pt(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .when_some(self.actions.reply.clone(), |d, (_, author)| {
                            d.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .child(format!("Replying to {author}")),
                                    )
                                    .child(
                                        icon_button("inbox-cancel-reply", "Cancel reply", "close")
                                            .size(px(20.))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.actions.reply = None;
                                                this.actions.post_error = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(content(0.1))
                                .bg(content(0.05))
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .px(px(12.))
                                        .py(px(8.))
                                        .when(self.actions.posting, |d| d.opacity(0.4))
                                        .child(self.actions.comment.clone()),
                                )
                                .child(
                                    div().px(px(8.)).pb(px(8.)).flex().justify_end().child(
                                        action(
                                            "inbox-post-comment",
                                            if self.actions.posting {
                                                "Posting..."
                                            } else if self.actions.reply.is_some() {
                                                "Reply"
                                            } else {
                                                "Comment"
                                            },
                                        )
                                        .px(px(12.))
                                        .bg(content(1.))
                                        .text_color(shell_fill())
                                        .when(!can_post, |d| d.opacity(0.4))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.post_comment(cx)),
                                        ),
                                    ),
                                ),
                        )
                        .when_some(self.actions.post_error.clone(), |d, text| {
                            d.child(error(text))
                        }),
                )
                .into_any_element()
        } else if discussion && ix == 1 {
            div()
                .pb(px(if self.detail.activity.is_empty() {
                    20.
                } else {
                    12.
                }))
                .children(self.discussion_heading(item, window, cx))
                .into_any_element()
        } else {
            div()
                .pb(px(if ix + 2 == count { 20. } else { 0. }))
                .child(self.discussion_row(item, ix - 2, window, cx))
                .into_any_element()
        };
        div()
            .id(("inbox-summary-row", ix))
            .w_full()
            .px(px(12.))
            .child(body)
            .into_any_element()
    }
}
