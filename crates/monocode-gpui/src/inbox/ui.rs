use super::Inbox;
use crate::theme::*;
use crate::ui::icon;
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, Role, SharedString, Stateful, div, prelude::*, px, rgb,
};
use monocode_core::inbox::{self as model, Provider};
use std::time::Duration;

pub(super) fn action(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    plain_action(id, label).hover(|s| s.bg(content(0.07)).text_color(content(1.)))
}
/// An [`action`] without its hover, for callers that set their own.
pub(super) fn plain_action(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    let id: SharedString = id.into();
    let label = label.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .h(px(28.))
        .px(px(10.))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(content(0.7))
        .cursor_pointer()
        .child(label)
}
/// The green of the tick that confirms a copy.
pub(super) const COPIED: Hsla = Hsla {
    h: 0.396,
    s: 0.72,
    l: 0.56,
    a: 1.,
};
pub(super) const COPIED_POP: Duration = Duration::from_millis(260);

pub(super) fn icon_action(
    id: impl Into<SharedString>,
    label: &str,
    name: &'static str,
) -> Stateful<Div> {
    icon_action_ink(id, label, name, content(0.7))
}
pub(super) fn icon_action_ink(
    id: impl Into<SharedString>,
    label: &str,
    name: &'static str,
    ink: Hsla,
) -> Stateful<Div> {
    icon_action_with(id, label, action_icon(name, ink), ink)
}
pub(super) fn icon_action_with(
    id: impl Into<SharedString>,
    label: &str,
    glyph: impl IntoElement,
    ink: Hsla,
) -> Stateful<Div> {
    let id: SharedString = id.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.to_owned())
        .h(px(28.))
        .px(px(10.))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(content(0.7))
        .cursor_pointer()
        .hover(move |s| {
            if ink == shell_fill() {
                s.bg(shell_fill().opacity(0.1)).text_color(ink)
            } else {
                s.bg(content(0.07)).text_color(content(1.))
            }
        })
        .child(glyph)
        .child(label.to_owned())
}
pub(super) fn action_icon(name: &'static str, ink: Hsla) -> gpui::Svg {
    icon(name, 14.).text_color(ink)
}
pub(super) fn relative_time(iso: &str) -> String {
    monocode_core::time::relative_phrase(
        model::timestamp_ms(iso),
        chrono::Utc::now().timestamp_millis(),
    )
}

pub(super) fn menu_row(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    checked: bool,
) -> Stateful<Div> {
    let id: SharedString = id.into();
    let label = label.into();
    div()
        .id(id)
        .role(Role::MenuItemCheckBox)
        .aria_label(label.clone())
        .h(px(28.))
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(content(0.8))
        .cursor_pointer()
        .hover(|s| s.bg(content(0.06)))
        .child(
            div()
                .size(px(14.))
                .when(checked, |d| d.child(icon("check", 14.))),
        )
        .child(div().flex_1().min_w_0().truncate().child(label))
}
pub(super) fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.))
        .pt(px(10.))
        .pb(px(4.))
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(content(0.4))
        .child(text.into())
}
pub(super) fn message(text: impl Into<SharedString>) -> Div {
    div()
        .p(px(12.))
        .text_size(px(12.))
        .line_height(px(19.))
        .text_color(content(0.5))
        .child(text.into())
}
/// A warning above the list that the rows below it may be incomplete.
pub(super) fn notice(text: impl Into<SharedString>) -> Div {
    message(text)
        .text_size(px(11.))
        .line_height(px(16.))
        .text_color(rgb(0xf59e0b))
}
/// Names the repositories a provider could not fetch, with the first reason.
pub(super) fn partial_summary(label: &str, failures: &[model::PartialFailure]) -> String {
    let mut repos = failures
        .iter()
        .map(|failure| failure.repo.as_str())
        .collect::<Vec<_>>();
    repos.dedup();
    let shown = repos.iter().take(3).copied().collect::<Vec<_>>().join(", ");
    let more = repos.len().saturating_sub(3);
    format!(
        "Couldn't load {label} items from {shown}{}: {}",
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        },
        failures[0].error
    )
}
pub(super) fn error(text: impl Into<SharedString>) -> Div {
    message(text).text_color(rgb(crate::ui::DANGER))
}
/// A provider's mark in its brand colour, or `idle` of the text colour.
pub(crate) fn provider_icon(provider: Provider, side: f32, idle: f32) -> gpui::Svg {
    icon(provider.mark(), side).text_color(
        provider
            .brand_color()
            .map_or_else(|| content(idle), |color| rgb(color).into()),
    )
}
/// "merge request" as the start of a label.
pub(super) fn sentence(noun: &str) -> SharedString {
    let mut chars = noun.chars();
    chars
        .next()
        .map(|first| format!("{}{}", first.to_uppercase(), chars.as_str()))
        .unwrap_or_default()
        .into()
}
pub(super) fn sentence_plural(noun: &str) -> SharedString {
    format!("{}s", sentence(noun)).into()
}
pub(super) fn provider_mark(provider: Provider) -> gpui::Svg {
    provider_icon(provider, 14., 0.8)
}

impl Inbox {
    pub(super) fn project_label(&self, path: &str, cx: &App) -> String {
        self.appearances.read(cx).label(path)
    }
    pub(super) fn project_mark(&self, path: &str, side: f32, cx: &App) -> AnyElement {
        self.appearances.read(cx).mark(path, side)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Inbox,
        detail::{Activity, body_key},
        document,
        list::toggle,
    };
    use super::*;
    use crate::inbox_service::InboxService;
    use gpui::{
        App, AssetSource, Bounds, Context, Entity, Focusable, Render, TestAppContext, Window,
        WindowBounds, WindowHandle, WindowOptions, point, size,
    };
    use monocode_core::inbox::{self as model, Details, Item, Provider, Snapshot, Thread};
    use std::path::PathBuf;

    struct Fixture {
        inbox: Entity<Inbox>,
        item: Item,
    }
    impl Render for Fixture {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.inbox.update(cx, |inbox, cx| {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(inbox.pr_actions(&self.item, cx))
                    .child(inbox.summary_view(&self.item, window, cx))
            })
        }
    }
    fn fixture(cx: &mut TestAppContext) -> WindowHandle<Fixture> {
        let window = cx.update(|cx| cx.open_window(WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(point(px(0.), px(0.)), size(px(1100.), px(700.))))),
            ..Default::default()
        }, |window, cx| cx.new(|cx| {
            let item = Item { provider: Provider::GitHub, kind: "pr".into(), state: "open".into(), number: 7, ..Default::default() };
            let inbox = cx.new(|cx| {
                let store = crate::store::Database::new(
                    monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
                );
                let mut view = Inbox::new(store, cx.new(|_| InboxService::default()), vec![], PathBuf::from("/private/tmp/inbox-regression"), window, cx);
                view.set_snapshot(Snapshot { items: vec![item.clone()], ..Default::default() }, cx);
                view.list.selected = Some(item.key());
                view.detail.details = Some(Details { body: "Description".into(), ..Default::default() });
                let comments = (0..100).map(|ix| model::Comment {
                    id: format!("comment-{ix}"), body: (0..30).map(|line| format!("### Finding {line}\n\nReview **retry handling** in `src/main.rs` before returning.\n\n")).collect(),
                    created_at: format!("2026-10-22T08:{:02}:00Z", ix % 60), ..Default::default()
                }).collect::<Vec<_>>();
                view.detail.documents = comments.iter().map(|comment| (comment.id.clone(), (body_key(&comment.body), cx.new(|cx| document::InboxDocument::new(comment.body.clone(), PathBuf::from("/repo"), PathBuf::new(), cx))))).collect();
                view.detail.thread = Some(Thread { comments, ..Default::default() });
                view.rebuild_activity();
                view
            });
            Fixture { inbox, item }
        })).unwrap());
        draw(window, cx);
        window
    }
    fn draw(window: WindowHandle<Fixture>, cx: &mut TestAppContext) {
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
    }
    #[gpui::test]
    fn a_detail_poll_that_finds_the_same_payload_rebuilds_nothing(cx: &mut TestAppContext) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let details = inbox.detail.details.clone().unwrap();
                    let thread = inbox.detail.thread.clone().unwrap();
                    inbox.detail.stale = false;
                    let revision = inbox.detail.activity_revision;
                    inbox.detail_loaded(
                        Ok(details.clone()),
                        Ok(thread.clone()),
                        Default::default(),
                        cx,
                    );
                    assert_eq!(
                        inbox.detail.activity_revision, revision,
                        "the same details and comments leave the rows alone"
                    );
                    let mut edited = thread;
                    edited.comments[0].body.push_str(" edited");
                    inbox.detail_loaded(Ok(details), Ok(edited), Default::default(), cx);
                    assert_eq!(inbox.detail.activity_revision, revision + 1);
                });
            })
            .unwrap();
    }
    #[gpui::test]
    fn the_inbox_opens_scoped_to_its_project_and_labels_projects_by_appearance(
        cx: &mut TestAppContext,
    ) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let home = PathBuf::from("/work/home");
                    let other = PathBuf::from("/work/other");
                    let mut state = model::ViewState::default();
                    state.scope_to(&[home.clone(), other.clone()], &home);
                    assert_eq!(
                        state.filters.hidden_projects,
                        vec!["/work/other".to_string()]
                    );
                    assert_eq!(inbox.project_label("/work/other", cx), "other");
                    inbox.appearances.clone().update(cx, |appearances, cx| {
                        appearances.set(
                            "/work/other".into(),
                            monocode_core::project_appearance::ProjectAppearance {
                                name: "Other app".into(),
                                ..Default::default()
                            },
                            cx,
                        )
                    });
                    assert_eq!(inbox.project_label("/work/other", cx), "Other app");
                });
            })
            .unwrap();
    }
    #[gpui::test]
    fn switching_projects_drops_the_previous_projects_selection_and_detail(
        cx: &mut TestAppContext,
    ) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let (a, b) = (PathBuf::from("/work/a"), PathBuf::from("/work/b"));
                    let item = |number, project: &PathBuf| Item {
                        provider: Provider::GitHub,
                        kind: "pr".into(),
                        state: "open".into(),
                        repo: format!("acme/app-{number}"),
                        number,
                        project_path: project.to_string_lossy().into_owned(),
                        ..Default::default()
                    };
                    inbox.set_snapshot(
                        Snapshot {
                            items: vec![item(1, &a), item(2, &b)],
                            ..Default::default()
                        },
                        cx,
                    );
                    inbox.set_context(vec![a.clone(), b.clone()], a.clone(), cx);
                    inbox.list.selected = Some(item(1, &a).key());
                    inbox.detail.details = Some(Details {
                        body: "From project A".into(),
                        ..Default::default()
                    });
                    inbox.detail.loading = true;
                    let request = inbox.detail.generation;
                    let scope = inbox.fetch_scope();

                    inbox.set_context(vec![a.clone(), b.clone()], b.clone(), cx);

                    assert_eq!(inbox.list.selected, None);
                    assert!(inbox.detail.details.is_none() && inbox.detail.thread.is_none());
                    assert!(inbox.detail.document.is_none() && inbox.detail.documents.is_empty());
                    assert!(!inbox.detail.loading);
                    assert_ne!(
                        inbox.detail.generation, request,
                        "project A's detail request must be discarded"
                    );
                    assert_ne!(inbox.fetch_scope(), scope, "a fetch made for A is stale");
                    assert_eq!(
                        inbox
                            .visible_indices(cx)
                            .iter()
                            .map(|&ix| inbox.list.rows[ix].key.clone())
                            .collect::<Vec<_>>(),
                        vec![item(2, &b).key()]
                    );
                });
            })
            .unwrap();
    }
    #[gpui::test]
    fn long_discussion_materializes_only_viewport_comments_and_reply_focus_reaches_composer(
        cx: &mut TestAppContext,
    ) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let measured = inbox
                        .detail
                        .documents
                        .values()
                        .filter(|(_, doc)| doc.read(cx).measured_rows() > 0)
                        .count();
                    assert!(
                        measured > 0 && measured < 10,
                        "only viewport/overscan cards should be laid out, got {measured}"
                    );
                    assert_eq!(inbox.detail.summary_scroll.item_count(), 103);
                    inbox.detail.summary_scroll.scroll_by(px(2500.));
                })
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |fixture, window, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    assert!(inbox.detail.summary_scroll.logical_scroll_top().item_ix > 3);
                    inbox.actions.reply = Some(("thread-1".into(), "Reviewer".into()));
                    inbox.detail.summary_scroll.remeasure_items(102..103);
                    inbox.detail.summary_scroll.scroll_to_end();
                    window.focus(&inbox.actions.comment.focus_handle(cx), cx);
                })
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |fixture, window, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    assert!(inbox.detail.summary_scroll.logical_scroll_top().item_ix > 90);
                    assert!(inbox.actions.comment.focus_handle(cx).is_focused(window));
                    inbox
                        .actions
                        .comment
                        .update(cx, |input, cx| input.set_text("A reply\n".repeat(8), cx));
                })
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |fixture, window, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    assert!(inbox.actions.comment.focus_handle(cx).is_focused(window));
                    assert_eq!(inbox.detail.summary_scroll.item_count(), 103);
                })
            })
            .unwrap();
    }
    #[gpui::test]
    fn expanding_comment_invalidates_its_height_and_preserves_timeline_order(
        cx: &mut TestAppContext,
    ) {
        let window = fixture(cx);
        let (id, previous) = window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let Activity::Comment(comment) = &inbox.detail.activity[0] else {
                        panic!()
                    };
                    let id = inbox.detail.thread.as_ref().unwrap().comments[*comment]
                        .id
                        .clone();
                    let doc = &inbox.detail.documents[&id].1;
                    let previous = doc.read(cx).measured_rows();
                    inbox.detail.expanded_comments.insert(id.clone());
                    inbox.detail.summary_scroll.remeasure();
                    (id, previous)
                })
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let doc = &inbox.detail.documents[&id].1;
                    assert!(doc.read(cx).measured_rows() > previous);
                    let Activity::Comment(first) = &inbox.detail.activity[0] else {
                        panic!()
                    };
                    assert_eq!(
                        inbox.detail.thread.as_ref().unwrap().comments[*first].id,
                        id
                    );
                    assert_eq!(inbox.detail.summary_scroll.logical_scroll_top().item_ix, 0);
                })
            })
            .unwrap();
    }
    #[gpui::test]
    fn linear_team_filters_hide_cached_issues_before_refresh(cx: &mut TestAppContext) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    inbox.list.state.source = Provider::Linear;
                    inbox.list.state.filters = model::Filters::default();
                    let items = ["web", "mobile"]
                        .into_iter()
                        .map(|team| Item {
                            provider: Provider::Linear,
                            identifier: format!("{team}-1"),
                            team_id: team.into(),
                            ..Default::default()
                        })
                        .collect();
                    inbox.set_snapshot(
                        Snapshot {
                            items,
                            ..Default::default()
                        },
                        cx,
                    );
                    let visible_teams = |inbox: &Inbox, cx: &App| {
                        inbox
                            .visible_indices(cx)
                            .into_iter()
                            .map(|ix| inbox.list.snapshot.items[ix].team_id.clone())
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(visible_teams(inbox, cx), ["web", "mobile"]);
                    toggle(&mut inbox.list.state.hidden_linear_teams, "web".into());
                    assert_eq!(visible_teams(inbox, cx), ["mobile"]);
                    inbox.list.selected = inbox.first_visible_key(cx);
                    inbox.filters_changed(false, cx);
                    assert_eq!(inbox.item().map(|item| item.team_id), Some("mobile".into()));
                    toggle(&mut inbox.list.state.hidden_linear_teams, "mobile".into());
                    assert!(inbox.visible_indices(cx).is_empty());
                    inbox.filters_changed(false, cx);
                    assert!(inbox.item().is_none());
                    toggle(&mut inbox.list.state.hidden_linear_teams, "web".into());
                    assert_eq!(visible_teams(inbox, cx), ["web"]);
                    inbox.list.state.hidden_linear_teams.clear();
                    assert_eq!(visible_teams(inbox, cx), ["web", "mobile"]);
                });
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_long_inbox_builds_only_the_rows_in_view(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1100.), px(700.)),
                    ))),
                    ..Default::default()
                },
                |window, cx| {
                    cx.new(|cx| {
                        let store = crate::store::Database::new(
                            monocode_core::store::Store::open(std::path::Path::new(":memory:"))
                                .unwrap(),
                        );
                        let mut inbox = Inbox::new(
                            store,
                            cx.new(|_| InboxService::default()),
                            vec![],
                            PathBuf::from("/private/tmp/inbox-regression"),
                            window,
                            cx,
                        );
                        let source = inbox.list.state.source;
                        let items = (1..=300)
                            .map(|number| Item {
                                provider: source,
                                kind: "issue".into(),
                                state: "open".into(),
                                repo: "acme/app".into(),
                                number,
                                title: format!("Issue {number}"),
                                ..Default::default()
                            })
                            .collect();
                        inbox.set_snapshot(
                            Snapshot {
                                items,
                                ..Default::default()
                            },
                            cx,
                        );
                        inbox
                    })
                },
            )
            .unwrap()
        });
        let keys = window
            .update(cx, |inbox, _, cx| {
                assert_eq!(inbox.visible_indices(cx).len(), 300);
                inbox
                    .list
                    .snapshot
                    .items
                    .iter()
                    .map(Item::key)
                    .collect::<Vec<_>>()
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.refresh().unwrap();
        let first = visual
            .debug_bounds(format!("inbox-item-{}", keys[0]).leak())
            .expect("the first row is in view");
        let second = visual
            .debug_bounds(format!("inbox-item-{}", keys[1]).leak())
            .unwrap();
        assert_eq!(second.top() - first.bottom(), px(2.), "rows keep their gap");
        assert!(
            visual
                .debug_bounds(format!("inbox-item-{}", keys[299]).leak())
                .is_none()
        );
    }
    #[gpui::test]
    fn arriving_comment_preserves_the_readers_item_and_offset(cx: &mut TestAppContext) {
        let window = fixture(cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, _| {
                    inbox.detail.summary_scroll.scroll_by(px(2500.))
                })
            })
            .unwrap();
        draw(window, cx);
        let before = window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, cx| {
                    let before = inbox.detail.summary_scroll.logical_scroll_top();
                    let comment = model::Comment {
                        id: "new-comment".into(),
                        body: "A new reply".into(),
                        created_at: "2026-10-22T09:00:00Z".into(),
                        ..Default::default()
                    };
                    let doc = cx.new(|cx| {
                        document::InboxDocument::new(
                            comment.body.clone(),
                            PathBuf::from("/repo"),
                            PathBuf::new(),
                            cx,
                        )
                    });
                    inbox
                        .detail
                        .documents
                        .insert(comment.id.clone(), (body_key(&comment.body), doc));
                    inbox.detail.thread.as_mut().unwrap().comments.push(comment);
                    inbox.rebuild_activity();
                    before
                })
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |fixture, _, cx| {
                fixture.inbox.update(cx, |inbox, _| {
                    let after = inbox.detail.summary_scroll.logical_scroll_top();
                    assert_eq!(after.item_ix, before.item_ix);
                    assert!((after.offset_in_item - before.offset_in_item).abs() < px(1.));
                    assert_eq!(inbox.detail.summary_scroll.item_count(), 104);
                })
            })
            .unwrap();
    }

    #[test]
    fn toolbar_icons_ship_distinct_assets() {
        let mut seen = Vec::new();
        for name in [
            "git-merge",
            "git-pull-request-draft",
            "git-pull-request-closed",
            "external-link",
        ] {
            let bytes = crate::assets::Assets.load(name).unwrap().unwrap();
            assert!(std::str::from_utf8(&bytes).unwrap().contains("<svg"));
            assert!(!seen.contains(&bytes), "{name} reuses another icon");
            seen.push(bytes);
        }
    }
}
