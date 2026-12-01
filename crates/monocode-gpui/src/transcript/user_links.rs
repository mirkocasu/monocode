//! A prompt's GitHub issue or pull request link as a chip with a hover card,
//! ported from src/features/sessions/ui/UserLinkPreview.tsx.
use super::*;
use crate::popover::Align;
use crate::ui::icon;
use gpui::{AnyElement, App, HighlightStyle, Hsla, StyledText, Task};
use monocode_core::inbox::{Details, Item};
use monocode_core::user_links::{GithubWorkItemLink, plain_text_summary};
use std::{
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};

const HOVER_OPEN_DELAY: Duration = Duration::from_millis(220);
const HOVER_CLOSE_DELAY: Duration = Duration::from_millis(100);
const CARD_WIDTH: f32 = 360.;
const VIOLET: u32 = 0xa78bfa;
const ROSE: u32 = 0xfb7185;
/// A looked-up item is shown this long before the next hover asks again.
const FRESH: Duration = Duration::from_secs(300);
/// A failed lookup is tried again by a hover this much later.
const RETRY: Duration = Duration::from_secs(30);
const CAPACITY: usize = 64;

type Key = (String, &'static str, u64);
fn key(work: &GithubWorkItemLink) -> Key {
    (work.repo.to_lowercase(), work.kind, work.number)
}

/// githubTasks.ts's workItemByKey and detailsByKey: the GitHub items the app
/// knows, from link lookups and from the Inbox list, so a chip and the Inbox
/// show one state.
#[derive(Default)]
pub(crate) struct WorkItems {
    items: HashMap<Key, (Item, Instant)>,
    details: HashMap<Key, (Details, Instant)>,
}
impl gpui::Global for WorkItems {}
impl WorkItems {
    fn item(&self, key: &Key) -> Option<&Item> {
        self.items.get(key).map(|(item, _)| item)
    }
    fn details(&self, key: &Key) -> Option<&Details> {
        self.details.get(key).map(|(details, _)| details)
    }
    /// Whether the item and the details are known and still fresh at `now`.
    fn fresh(&self, key: &Key, now: Instant) -> (bool, bool) {
        let fresh = |at: Instant| now.saturating_duration_since(at) < FRESH;
        (
            self.items.get(key).is_some_and(|(_, at)| fresh(*at)),
            self.details.get(key).is_some_and(|(_, at)| fresh(*at)),
        )
    }
    fn remember_item(&mut self, key: Key, item: Item, now: Instant) {
        make_room(&mut self.items, &key, now);
        self.items.insert(key, (item, now));
    }
    /// The card shows the body only as a plain-text summary, so the summary
    /// replaces the body once here instead of on every render.
    fn remember_details(&mut self, key: Key, mut details: Details, now: Instant) {
        details.body = plain_text_summary(&details.body);
        make_room(&mut self.details, &key, now);
        self.details.insert(key, (details, now));
    }
    /// The Inbox listed `items`: the ones chips looked up take the listed
    /// state, so a chip and the Inbox agree. The rest stay out: a long list
    /// would push the looked-up items out of the bounded cache.
    pub(crate) fn refresh_from_inbox(items: &[Item], cx: &mut App) {
        let Some(known) = cx.try_global::<Self>() else {
            return;
        };
        let key = |item: &Item| {
            let kind = match item.kind.as_str() {
                "pr" => "pr",
                "issue" => "issue",
                _ => return None,
            };
            (item.provider == monocode_core::inbox::Provider::GitHub && item.number > 0)
                .then(|| (item.repo.to_lowercase(), kind, item.number as u64))
                .filter(|key| known.items.contains_key(key))
        };
        let listed: Vec<_> = items
            .iter()
            .filter_map(|item| Some((key(item)?, item.clone())))
            .collect();
        if listed.is_empty() {
            return;
        }
        let now = Instant::now();
        let known = cx.global_mut::<Self>();
        for (key, item) in listed {
            known.items.insert(key, (item, now));
        }
    }
}
/// Keeps a map under `CAPACITY`: stale entries go first, then everything.
fn make_room<T>(map: &mut HashMap<Key, (T, Instant)>, key: &Key, now: Instant) {
    if map.len() < CAPACITY || map.contains_key(key) {
        return;
    }
    map.retain(|_, (_, at)| now.saturating_duration_since(*at) < FRESH);
    if map.len() >= CAPACITY {
        map.clear();
    }
}
fn peek_item(key: &Key, cx: &App) -> Option<Item> {
    cx.try_global::<WorkItems>()?.item(key).cloned()
}
fn peek_details(key: &Key, cx: &App) -> Option<Details> {
    cx.try_global::<WorkItems>()?.details(key).cloned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    Loading,
    Ready,
    Unavailable,
}

/// The open hover card, keyed by its prompt's source index.
#[derive(Default)]
pub(super) struct Cards {
    open: Option<(usize, GithubWorkItemLink)>,
    anchors: HashMap<usize, AnchorSlot>,
    opening: Option<Task<()>>,
    closing: Option<Task<()>>,
    /// The last lookup a chip of this view started, and when it ended.
    loads: HashMap<Key, (Load, Instant)>,
}
impl Cards {
    /// Whether a hover at `now` should look `key` up: not while a lookup
    /// runs, not right after a failure, and not while what is known is fresh.
    fn should_load(&self, key: &Key, known: Option<&WorkItems>, now: Instant) -> bool {
        match self.loads.get(key) {
            Some((Load::Loading, _)) => false,
            Some((Load::Unavailable, at)) if now.saturating_duration_since(*at) < RETRY => false,
            _ => known.is_none_or(|known| known.fresh(key, now) != (true, true)),
        }
    }
    /// Forgets the chips of rows from source row `len` on.
    pub(super) fn retain_sources(&mut self, len: usize) {
        self.anchors.retain(|&start, _| start < len);
        self.loads.retain(|_, (load, _)| *load == Load::Loading);
        if self.open.as_ref().is_some_and(|(start, _)| *start >= len) {
            self.open = None;
            self.opening = None;
            self.closing = None;
        }
    }
}

impl TranscriptView {
    /// A text chunk with its link drawn as a chip. Lines before and after the
    /// link stay one text run; only the link's line flows word by word.
    pub(super) fn user_link_text(
        &mut self,
        text: &SharedString,
        link: &UserMessageLink,
        row: RowKey,
        message_start: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // One search pass and one selection handle for every piece of the chunk.
        let pieces = Pieces {
            text: text.clone(),
            highlights: markdown::mark_styles(
                text,
                vec![],
                self.markdown_cache.search_for(message_start),
            ),
            selection: self
                .text_selection(row, message_start, false, cx)
                .map(|selection| selection.with_text(text.clone())),
        };
        let Some(work) = link.link.github_work_item.clone() else {
            return pieces.piece(0..text.len());
        };
        let url = link.range.clone();
        let line_start = text[..url.start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[url.end..]
            .find('\n')
            .map_or(text.len(), |i| url.end + i);
        // The space after the link is text in React; here it is the chip's gap.
        let space_after = text[url.end..line_end].starts_with([' ', '\t']);
        let line = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .children(words(text, line_start..url.start).map(|range| pieces.piece(range)))
            .child(self.work_item_chip(message_start, &link.link.url, &work, cx))
            .when(space_after, |d| d.child(space()))
            .children(words(text, url.end..line_end).map(|range| pieces.piece(range)));
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(line_start > 0, |d| d.child(pieces.piece(0..line_start - 1)))
            .child(line)
            .when(line_end < text.len(), |d| {
                d.child(pieces.piece(line_end + 1..text.len()))
            })
            .into_any_element()
    }
    /// GithubWorkItemPreview's compact chip: "PR #12" or "Issue #7".
    fn work_item_chip(
        &mut self,
        message_start: usize,
        url: &str,
        work: &GithubWorkItemLink,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let anchor = self
            .work_item_cards
            .anchors
            .entry(message_start)
            .or_default()
            .clone();
        let pr = work.kind == "pr";
        let ink = rgb(if pr { VIOLET } else { crate::ui::SUCCESS });
        let title = peek_item(&key(work), cx)
            .map(|item| item.title.trim().to_owned())
            .filter(|title| !title.is_empty());
        let label = format!(
            "Open {} #{} in {}{}",
            if pr { "pull request" } else { "issue" },
            work.number,
            work.repo,
            title.map(|t| format!(": {t}")).unwrap_or_default()
        );
        let open_url = url.to_owned();
        let hovered = work.clone();
        div()
            .id(("work-item-chip", message_start))
            .role(Role::Link)
            .aria_label(label)
            .relative()
            .mx(px(1.))
            .pb(px(1.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .cursor_pointer()
            .text_size(px(12.))
            .line_height(px(16.))
            .child(anchor.probe())
            .child(
                div()
                    .h(px(18.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .rounded(px(6.))
                    .bg(alpha(ink, 0.1))
                    .text_color(alpha(ink, 0.9))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(
                        icon(if pr { "git-pull-request" } else { "circle-dot" }, 12.)
                            .text_color(alpha(ink, 0.9)),
                    )
                    .child(format!(
                        "{} #{}",
                        if pr { "PR" } else { "Issue" },
                        work.number
                    )),
            )
            .on_hover(cx.listener(move |this, hovered_now: &bool, _, cx| {
                if *hovered_now {
                    this.show_work_item_card(message_start, hovered.clone(), cx);
                } else {
                    this.hide_work_item_card_after_delay(cx);
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.hide_work_item_card(cx);
                cx.open_url(&open_url);
            }))
            .into_any_element()
    }
    fn show_work_item_card(
        &mut self,
        message_start: usize,
        work: GithubWorkItemLink,
        cx: &mut Context<Self>,
    ) {
        let cards = &mut self.work_item_cards;
        cards.closing = None;
        if cards
            .open
            .as_ref()
            .is_some_and(|(at, _)| *at == message_start)
        {
            return;
        }
        cards.opening = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_OPEN_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.work_item_cards.opening = None;
                this.load_work_item(&work, cx);
                this.work_item_cards.open = Some((message_start, work));
                cx.notify();
            });
        }));
    }
    fn hide_work_item_card_after_delay(&mut self, cx: &mut Context<Self>) {
        let cards = &mut self.work_item_cards;
        cards.opening = None;
        if cards.open.is_none() {
            return;
        }
        cards.closing = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_CLOSE_DELAY).await;
            let _ = this.update(cx, |this, cx| this.hide_work_item_card(cx));
        }));
    }
    fn hide_work_item_card(&mut self, cx: &mut Context<Self>) {
        let cards = &mut self.work_item_cards;
        cards.opening = None;
        cards.closing = None;
        if cards.open.take().is_some() {
            cx.notify();
        }
    }
    fn load_work_item(&mut self, work: &GithubWorkItemLink, cx: &mut Context<Self>) {
        let key = key(work);
        let now = Instant::now();
        let known = cx.try_global::<WorkItems>();
        if !self.work_item_cards.should_load(&key, known, now) {
            return;
        }
        let (item_fresh, details_fresh) =
            known.map_or((false, false), |known| known.fresh(&key, now));
        self.work_item_cards
            .loads
            .insert(key.clone(), (Load::Loading, now));
        let cwd = self.file_link_base.clone().unwrap_or_else(|| ".".into());
        let (repo, kind, number) = (work.repo.clone(), work.kind, work.number as i64);
        let executor = cx.background_executor().clone();
        let fetch_item = (!item_fresh).then(|| {
            let (cwd, repo) = (cwd.clone(), repo.clone());
            executor.spawn(async move {
                monocode_core::inbox::github_work_item(Path::new(&cwd), &repo, kind, number)
            })
        });
        let fetch_details = (!details_fresh).then(|| {
            executor.spawn(async move {
                monocode_core::inbox::github_work_item_details(Path::new(&cwd), &repo, kind, number)
            })
        });
        cx.spawn(async move |this, cx| {
            let item = match fetch_item {
                Some(task) => task.await.ok(),
                None => None,
            };
            let details = match fetch_details {
                Some(task) => task.await.ok(),
                None => None,
            };
            let _ = this.update(cx, |this, cx| {
                this.work_item_loaded(key, item, details, Instant::now(), cx);
            });
        })
        .detach();
    }
    /// A lookup ended with what it could fetch. Something already known, even
    /// stale, keeps the card readable when the fetch failed.
    fn work_item_loaded(
        &mut self,
        key: Key,
        item: Option<Item>,
        details: Option<Details>,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let known = cx.default_global::<WorkItems>();
        if let Some(item) = item {
            known.remember_item(key.clone(), item, now);
        }
        if let Some(details) = details {
            known.remember_details(key.clone(), details, now);
        }
        let load = if known.fresh(&key, now) == (true, true) {
            Load::Ready
        } else {
            Load::Unavailable
        };
        self.work_item_cards.loads.insert(key, (load, now));
        cx.notify();
    }
    /// The open chip's card, above it (GithubWorkItemCard).
    pub(super) fn work_item_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (message_start, work) = self.work_item_cards.open.clone()?;
        let anchor = self.work_item_cards.anchors.get(&message_start)?.clone();
        let key = key(&work);
        let item = peek_item(&key, cx);
        let details = peek_details(&key, cx);
        let load = self
            .work_item_cards
            .loads
            .get(&key)
            .map_or(Load::Loading, |(load, _)| *load);
        let pr = work.kind == "pr";
        let (status_icon, status_label, status_ink) = status(pr, item.as_ref());
        let summary = details.as_ref().map(|d| d.body.clone()).unwrap_or_default();
        let updated = item
            .as_ref()
            .map(|item| {
                monocode_core::time::relative_phrase(
                    monocode_core::inbox::timestamp_ms(&item.updated_at),
                    monocode_core::time::now_ms() as i64,
                )
            })
            .unwrap_or_default();
        let author = details
            .as_ref()
            .map(|d| (d.author.clone(), d.author_avatar_url.clone()))
            .filter(|(name, _)| !name.is_empty());
        let branches = details
            .as_ref()
            .filter(|d| pr && !d.base_ref_name.is_empty() && !d.head_ref_name.is_empty())
            .map(|d| format!("{} ← {}", d.base_ref_name, d.head_ref_name));
        let labels = item.as_ref().map_or(&[][..], |i| &i.labels[..]);
        let assignees = item.as_ref().map_or(&[][..], |i| &i.assignees[..]);
        let summary_text = |text: String| {
            div()
                .mt(px(6.))
                .text_size(px(11.))
                .line_height(px(11. * 1.45))
                .text_color(content(0.55))
                .line_clamp(3)
                .text_ellipsis()
                .child(text)
        };
        let headline = |text: String| {
            div()
                .text_size(px(13.))
                .line_height(px(13. * 1.35))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(content(1.))
                .child(text)
        };
        let body = match (&item, load) {
            (Some(item), _) => div()
                .child(headline(item.title.clone()).mt(px(8.)).line_clamp(2).text_ellipsis())
                .when(!summary.is_empty(), |d| d.child(summary_text(summary.clone())))
                .into_any_element(),
            (None, Load::Loading) => skeleton(),
            (None, _) => div()
                .mt(px(8.))
                .child(headline(format!(
                    "{} #{}",
                    if pr { "Pull request" } else { "Issue" },
                    work.number
                )))
                .child(if summary.is_empty() {
                    div()
                        .mt_1()
                        .text_size(px(11.))
                        .line_height(px(11. * 1.625))
                        .text_color(content(0.5))
                        .child(
                            "Details aren't available here, but the link can still be opened on GitHub.",
                        )
                } else {
                    summary_text(summary.clone())
                })
                .into_any_element(),
        };
        let card = div()
            .id("github-work-item-card")
            .role(Role::Tooltip)
            .min_w_0()
            .flex()
            .flex_col()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if *hovered {
                    this.work_item_cards.closing = None;
                } else {
                    this.hide_work_item_card_after_delay(cx);
                }
            }))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .child(icon(status_icon, 16.).text_color(status_ink))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(content(0.65))
                            .child(work.repo.clone()),
                    )
                    .child(div().flex_shrink_0().text_color(content(0.35)).child("·"))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(crate::fonts::mono())
                            .text_color(content(0.5))
                            .child(format!("#{}", work.number)),
                    )
                    .child(
                        div()
                            .ml_auto()
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(content(0.07))
                            .px_2()
                            .py(px(2.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(status_ink)
                            .child(status_label),
                    ),
            )
            .child(body)
            .when(author.is_some() || !updated.is_empty(), |d| {
                d.child(
                    div()
                        .mt(px(10.))
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(10.))
                        .text_color(content(0.45))
                        .when_some(author.clone(), |d, (name, avatar)| {
                            d.child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(crate::inbox::avatar_image(
                                        monocode_core::inbox::Provider::GitHub,
                                        &name,
                                        &avatar,
                                        16.,
                                        window,
                                        cx,
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(content(0.55))
                                            .child(name),
                                    ),
                            )
                        })
                        .when(author.is_some() && !updated.is_empty(), |d| d.child("·"))
                        .when(!updated.is_empty(), |d| {
                            d.child(div().flex_shrink_0().child(format!("Updated {updated}")))
                        }),
                )
            })
            .when_some(branches, |d, branches| {
                d.child(
                    div()
                        .mt_2()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(content(0.045))
                        .px_2()
                        .py(px(6.))
                        .text_size(px(10.))
                        .text_color(content(0.5))
                        .child(icon("git-compare", 14.).text_color(content(0.5)))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .child(branches),
                        ),
                )
            })
            .when(!labels.is_empty() || !assignees.is_empty(), |d| {
                d.child(
                    div()
                        .mt(px(10.))
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(labels.iter().take(3).map(label_chip))
                                .when(labels.len() > 3, |d| {
                                    d.child(
                                        div()
                                            .px_1()
                                            .text_size(px(9.))
                                            .text_color(content(0.35))
                                            .child(format!("+{}", labels.len() - 3)),
                                    )
                                }),
                        )
                        .when(!assignees.is_empty(), |d| {
                            let names = assignees
                                .iter()
                                .map(|p| p.login.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            let mut stack = div()
                                .id("work-item-assignees")
                                .aria_label(format!("Assigned to {names}"))
                                .flex_shrink_0()
                                .flex();
                            for (ix, person) in assignees.iter().take(3).enumerate() {
                                stack = stack.child(
                                    div()
                                        .when(ix > 0, |d| d.ml(px(-4.)))
                                        .rounded_full()
                                        .border_1()
                                        .border_color(crate::theme::pane_fill())
                                        .child(crate::inbox::avatar_image(
                                            monocode_core::inbox::Provider::GitHub,
                                            &person.login,
                                            &person.avatar_url,
                                            16.,
                                            window,
                                            cx,
                                        )),
                                );
                            }
                            d.child(stack)
                        }),
                )
            })
            .child(
                div()
                    .mt_3()
                    .pt_2()
                    .border_t_1()
                    .border_color(content(0.07))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(10.))
                    .text_color(content(0.35))
                    .child(icon("external-link", 12.).text_color(content(0.35)))
                    .child("Click the chip to open on GitHub"),
            );
        let dismiss = cx.weak_entity();
        Some(
            popover("github-work-item-popover", Anchor::Slot(anchor))
                .side(Side::Top)
                .align(Align::Start)
                .gap(6.)
                .width(CARD_WIDTH)
                .padding(14.)
                .allow_outside_press()
                .on_dismiss(move |_, cx| {
                    let _ = dismiss.update(cx, |this, cx| this.hide_work_item_card(cx));
                })
                .child(card)
                .into_any_element(),
        )
    }
}

/// A chunk's shared search highlights and selection, cut per piece.
struct Pieces {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selection: Option<crate::transcript::selection::TextSelection>,
}
impl Pieces {
    /// `range` of the chunk, selectable and search-highlighted in place.
    fn piece(&self, range: Range<usize>) -> AnyElement {
        let piece = &self.text[range.clone()];
        // A word's trailing whitespace is the gap after it, as rich_inline's.
        let word = piece.trim_end_matches([' ', '\t']);
        let gap = word.len() < piece.len();
        let end = range.start + word.len();
        let highlights = self
            .highlights
            .iter()
            .filter_map(|(r, style)| {
                let (start, stop) = (r.start.max(range.start), r.end.min(end));
                (start < stop).then(|| (start - range.start..stop - range.start, *style))
            })
            .collect::<Vec<_>>();
        let word: SharedString = word.to_owned().into();
        let styled = StyledText::new(word.clone()).with_highlights(highlights);
        let layout = styled.layout().clone();
        let child = styled.into_any_element();
        let child = match &self.selection {
            Some(selection) => selection.offset(range.start).wrap(word, layout, child),
            None => child,
        };
        // GPUI measures a text leaf's min-content width unwrapped, so as a
        // bare flex item it can't shrink below its longest line. A whole
        // chunk would overflow the bubble instead of wrapping.
        div()
            .flex()
            .child(div().min_w_0().child(child))
            .when(gap, |d| d.child(space()))
            .into_any_element()
    }
}

/// One space at the bubble's 14px text.
fn space() -> gpui::Div {
    div().w(px(14. * 0.25)).h(px(1.))
}

/// Byte ranges of `range`'s words, each with the spaces that follow it.
fn words(text: &str, range: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut at = range.start;
    text[range.clone()]
        .split_inclusive([' ', '\t'])
        .map(move |part| {
            let start = at;
            at += part.len();
            start..at
        })
        .filter(|r| !text[r.clone()].trim().is_empty())
}

fn alpha(color: gpui::Rgba, a: f32) -> Hsla {
    let mut color: Hsla = color.into();
    color.a = a;
    color
}

/// workItemStatus: draft before merged before closed, as the React card.
fn status(pr: bool, item: Option<&Item>) -> (&'static str, &'static str, Hsla) {
    let open_icon = if pr { "git-pull-request" } else { "circle-dot" };
    match item {
        None => (
            open_icon,
            if pr { "Pull request" } else { "Issue" },
            content(0.5),
        ),
        Some(item) if item.draft => ("git-pull-request-draft", "Draft", content(0.5)),
        Some(item) if item.state == "merged" => ("git-merge", "Merged", alpha(rgb(VIOLET), 0.9)),
        Some(item) if item.state == "closed" => (
            if pr {
                "git-pull-request-closed"
            } else {
                "circle-x"
            },
            "Closed",
            alpha(rgb(ROSE), 0.9),
        ),
        Some(_) => (open_icon, "Open", alpha(rgb(crate::ui::SUCCESS), 0.9)),
    }
}

fn label_chip(label: &monocode_core::inbox::Label) -> gpui::Div {
    let dot =
        crate::theme::parse_hex(&label.color).map_or_else(|| content(0.55), |c| rgb(c).into());
    div()
        .max_w(px(112.))
        .flex()
        .items_center()
        .gap_1()
        .rounded_full()
        .border_1()
        .border_color(content(0.1))
        .bg(content(0.035))
        .px(px(6.))
        .py(px(2.))
        .text_size(px(9.))
        .text_color(content(0.55))
        .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(dot))
        .child(div().min_w_0().truncate().child(label.name.clone()))
}

fn skeleton() -> AnyElement {
    let bar = |width: gpui::DefiniteLength, height: f32, alpha: f32| {
        div()
            .h(px(height))
            .w(width)
            .rounded(px(4.))
            .bg(content(alpha))
    };
    div()
        .id("work-item-loading")
        .aria_label("Loading GitHub details")
        .mt(px(10.))
        .flex()
        .flex_col()
        .gap_2()
        .child(bar(gpui::relative(0.8), 12., 0.1))
        .child(bar(gpui::relative(1.), 8., 0.07))
        .child(bar(gpui::relative(2. / 3.), 8., 0.07))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, TestAppContext, WindowBounds, WindowOptions, point, size};
    use monocode_core::transcript::Role as RowRole;

    #[gpui::test]
    fn a_prompt_with_a_plain_link_wraps_inside_its_bubble(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(900.), px(600.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| cx.new(|_| TranscriptView::new()),
            )
            .unwrap()
        });
        window
            .update(cx, |view, _, cx| {
                let mut source = monocode_core::transcript::Transcript::default();
                source.begin(RowRole::User);
                source.append(&format!(
                    "{}see https://github.com/spacedriveapp/spacedrive for ideas",
                    "a long sentence that needs several lines ".repeat(8)
                ));
                view.patch(0, source.rows, cx);
            })
            .unwrap();
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, _| {
                assert!(view.messages[0].user_link.is_some());
                let bubble = window
                    .painted_quads()
                    .into_iter()
                    .find(|quad| quad.background == user_bubble_fill().into())
                    .unwrap();
                // Unwrapped, the text runs past the bubble on one 20px line.
                let lines = (bubble.bounds.size.height.0 / window.scale_factor() - 16.) / 20.;
                assert!(lines >= 3., "the prompt wraps: {lines} lines");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_pasted_pull_request_becomes_an_unclamped_chip_with_a_hover_card(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(900.), px(600.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| cx.new(|_| TranscriptView::new()),
            )
            .unwrap()
        });
        let work = GithubWorkItemLink {
            kind: "pr",
            repo: "acme/chip-test".into(),
            number: 1142,
        };
        // Seed the app cache so the card never shells out to `gh`.
        cx.update(|cx| {
            let known = cx.default_global::<WorkItems>();
            known.remember_item(
                key(&work),
                Item {
                    title: "Fix long bubble widths".into(),
                    state: "merged".into(),
                    ..Default::default()
                },
                Instant::now(),
            );
            known.remember_details(key(&work), Details::default(), Instant::now());
        });
        let tail = (1..=12)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        window
            .update(cx, |view, _, cx| {
                let mut source = monocode_core::transcript::Transcript::default();
                source.begin(RowRole::User);
                source.append(&format!(
                    "hey lets review this pr\n\nhttps://github.com/acme/chip-test/pull/1142 its for the native one\n{tail}"
                ));
                view.patch(0, source.rows, cx);
                view.visible = true;
            })
            .unwrap();
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let (chunk, link) = view.messages[0].user_link.clone().unwrap();
                assert_eq!(chunk, 0);
                assert_eq!(link.link.github_work_item, Some(work.clone()));
                // React shows a message with a link preview in full.
                assert!(view.indexed.clamped_prompts.is_empty());
                // The chip sits on the third line, after the blank one, below
                // the transcript's top inset and the bubble's padding.
                let chip = view.work_item_cards.anchors[&0].get().unwrap();
                let top = view.list.bounds_for_item(0).unwrap().top();
                assert!(chip.top() - top >= px(40.), "{chip:?} {top:?}");
                assert!(chip.top() - top < px(100.), "{chip:?} {top:?}");
                // Every chunk is shown: two rows for this message.
                assert_eq!(view.rows.len(), 2);
                view.show_work_item_card(0, work.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.work_item_cards.open.is_none())
            })
            .unwrap();
        cx.executor().advance_clock(HOVER_OPEN_DELAY);
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(!view.work_item_cards.loads.contains_key(&key(&work)));
                assert!(view.work_item_card(window, cx).is_some());
                let item = peek_item(&key(&work), cx);
                assert_eq!(status(true, item.as_ref()).1, "Merged");
                view.hide_work_item_card_after_delay(cx);
            })
            .unwrap();
        cx.executor().advance_clock(HOVER_CLOSE_DELAY);
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.work_item_cards.open.is_none())
            })
            .unwrap();
    }

    fn work(number: u64) -> GithubWorkItemLink {
        GithubWorkItemLink {
            kind: "pr",
            repo: "acme/cache-test".into(),
            number,
        }
    }

    #[test]
    fn a_stale_item_is_looked_up_again_and_a_failure_is_retried_later() {
        let start = Instant::now();
        let key = key(&work(7));
        let mut known = WorkItems::default();
        let mut cards = Cards::default();
        assert!(cards.should_load(&key, Some(&known), start));
        cards.loads.insert(key.clone(), (Load::Loading, start));
        assert!(!cards.should_load(&key, Some(&known), start));

        // The lookup failed: the next hover waits, then tries again.
        cards.loads.insert(key.clone(), (Load::Unavailable, start));
        assert!(!cards.should_load(&key, Some(&known), start + RETRY / 2));
        assert!(cards.should_load(&key, Some(&known), start + RETRY));

        known.remember_item(key.clone(), Item::default(), start);
        known.remember_details(key.clone(), Details::default(), start);
        cards.loads.insert(key.clone(), (Load::Ready, start));
        assert!(!cards.should_load(&key, Some(&known), start + FRESH / 2));
        // A pull request merged meanwhile is seen after the fresh window, and
        // the old state stays readable until the answer arrives.
        assert!(cards.should_load(&key, Some(&known), start + FRESH));
        assert!(known.item(&key).is_some());
    }

    #[test]
    fn details_keep_the_summary_the_card_shows() {
        let mut known = WorkItems::default();
        let key = key(&work(3));
        let body = "## Summary\n\nFixes [the bug](https://x.y) in `foo`.";
        known.remember_details(
            key.clone(),
            Details {
                body: body.into(),
                ..Default::default()
            },
            Instant::now(),
        );
        assert_eq!(known.details(&key).unwrap().body, plain_text_summary(body));
        assert_eq!(
            known.details(&key).unwrap().body,
            "Summary Fixes the bug in foo ."
        );
    }

    #[test]
    fn the_work_item_cache_is_bounded() {
        let start = Instant::now();
        let mut known = WorkItems::default();
        for number in 0..CAPACITY as u64 {
            known.remember_item(key(&work(number)), Item::default(), start);
            known.remember_details(key(&work(number)), Details::default(), start);
        }
        // Full of stale entries: only those go.
        let later = start + FRESH;
        known.remember_item(key(&work(1000)), Item::default(), later);
        assert_eq!(known.items.len(), 1);
        for number in 0..2 * CAPACITY as u64 {
            known.remember_item(key(&work(number)), Item::default(), later);
            known.remember_details(key(&work(number)), Details::default(), later);
            assert!(known.items.len() <= CAPACITY);
            assert!(known.details.len() <= CAPACITY);
        }
    }

    #[gpui::test]
    fn chips_show_the_state_the_inbox_listed(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let listed = |number: i64| Item {
                provider: monocode_core::inbox::Provider::GitHub,
                kind: "pr".into(),
                repo: "Acme/Cache-Test".into(),
                number,
                state: "closed".into(),
                ..Default::default()
            };
            let linear = Item {
                provider: monocode_core::inbox::Provider::Linear,
                kind: "issue".into(),
                number: 7,
                ..Default::default()
            };
            let start = Instant::now();
            cx.default_global::<WorkItems>().remember_item(
                key(&work(7)),
                Item {
                    state: "open".into(),
                    ..Default::default()
                },
                start,
            );
            // A list longer than the cache leaves the looked-up item in it.
            let mut list: Vec<_> = (100..100 + 2 * CAPACITY as i64).map(listed).collect();
            list.extend([linear, listed(7)]);
            WorkItems::refresh_from_inbox(&list, cx);
            let item = peek_item(&key(&work(7)), cx).expect("the looked-up pull request");
            assert_eq!(item.state, "closed");
            assert_eq!(cx.global::<WorkItems>().items.len(), 1);
        });
    }

    #[gpui::test]
    fn a_failed_lookup_leaves_the_card_unavailable_until_the_retry(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let key = key(&work(9));
            let now = Instant::now();
            view.work_item_loaded(key.clone(), None, None, now, cx);
            assert_eq!(view.work_item_cards.loads[&key].0, Load::Unavailable);
            let known = cx.try_global::<WorkItems>();
            assert!(!view.work_item_cards.should_load(&key, known, now));
            assert!(view.work_item_cards.should_load(&key, known, now + RETRY));
        });
    }
}
