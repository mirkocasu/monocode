//! Cmd+P's project-file search and `>` command palette.
use crate::ui::icon;
use crate::{commands, input, search::SearchGate, theme::*};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Role, Subscription, Window, div,
    prelude::*, px,
};
use monocode_core::{files::ProjectIndex, search};
use std::sync::{Arc, atomic::Ordering};

#[derive(Clone, Copy)]
pub(crate) enum Command {
    New,
    Project,
    Model,
    Effort,
    Settings,
    Sidebar,
    Panel,
    Terminal,
    Layout,
    WorkspaceStyle,
    Plan,
    Operator,
    Orchestrator,
}
const COMMANDS: &[(Command, &str, Option<&commands::Command>)] = &[
    (
        Command::New,
        "New conversation",
        Some(&commands::NEW_SESSION),
    ),
    (
        Command::Project,
        "Open project",
        Some(&commands::OPEN_PROJECT),
    ),
    (
        Command::Model,
        "Switch model",
        Some(&commands::SWITCH_MODEL),
    ),
    (
        Command::Effort,
        "Change effort",
        Some(&commands::CHANGE_EFFORT),
    ),
    (
        Command::Settings,
        "Open settings",
        Some(&commands::SETTINGS),
    ),
    (
        Command::Sidebar,
        "Toggle sidebar",
        Some(&commands::TOGGLE_SIDEBAR),
    ),
    (
        Command::Panel,
        "Toggle files and changes",
        Some(&commands::TOGGLE_RIGHT_PANEL),
    ),
    (
        Command::Terminal,
        "Toggle terminal",
        Some(&commands::TOGGLE_TERMINAL),
    ),
    (
        Command::Layout,
        "Switch workspace layout",
        Some(&commands::TOGGLE_LAYOUT),
    ),
    (
        Command::WorkspaceStyle,
        "Switch rounded or boxy workspace",
        Some(&commands::TOGGLE_WORKSPACE_STYLE),
    ),
    (Command::Plan, "Toggle Plan mode", None),
    (Command::Operator, "Toggle Operator", None),
    (Command::Orchestrator, "Toggle Orchestrator", None),
];
pub(crate) enum Picked {
    File(String),
    Command(Command),
    Dismiss,
}
#[derive(Clone)]
struct Row {
    label: String,
    detail: String,
    path: Option<String>,
    command: Option<Command>,
}
pub(crate) struct QuickOpen {
    pub(crate) search: Entity<input::Input>,
    index: Option<Arc<ProjectIndex>>,
    rows: Vec<Row>,
    active: usize,
    scroll: gpui::ScrollHandle,
    loading: bool,
    error: Option<String>,
    _listing_gate: SearchGate,
    rank_gate: SearchGate,
    _changed: Subscription,
}
impl EventEmitter<Picked> for QuickOpen {}
impl Focusable for QuickOpen {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}
impl QuickOpen {
    pub(crate) fn new(cwd: String, palette: bool, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            input::Input::field(
                "Go to file or run a command",
                "Search files by name…  (> for commands)",
                content(0.35),
                cx,
            )
        });
        if palette {
            search.update(cx, |input, cx| input.set_text(">".into(), cx));
        }
        let changed = cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
            this.active = 0;
            this.rank(cx);
        });
        let listing_gate = SearchGate::default();
        let cached = monocode_core::files::cached_project_index(&cwd);
        let loading = cached.is_none();
        if loading {
            let flag = listing_gate.token();
            let check = flag.clone();
            let work = cx
                .background_executor()
                .spawn(async move { monocode_core::files::project_index(&cwd, Some(&flag)) });
            cx.spawn(async move |this, cx| {
                let result = work.await;
                if check.load(Ordering::Acquire) {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    this.loading = false;
                    match result {
                        Ok(index) => this.index = Some(index),
                        Err(e) => this.error = Some(e),
                    };
                    this.rank(cx);
                });
            })
            .detach();
        }
        let mut this = Self {
            search,
            index: cached,
            rows: Vec::new(),
            active: 0,
            scroll: gpui::ScrollHandle::new(),
            loading,
            error: None,
            _listing_gate: listing_gate,
            rank_gate: SearchGate::default(),
            _changed: changed,
        };
        this.rank(cx);
        this
    }
    fn rank(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).text().trim().to_owned();
        if let Some(cmd_query) = query.strip_prefix('>') {
            self.rank_gate.reset();
            let fq = search::FuzzyQuery::new(cmd_query.trim());
            let mut commands: Vec<_> = COMMANDS
                .iter()
                .filter_map(|(command, label, hint)| {
                    fq.score(label).map(|score| {
                        (
                            score,
                            Row {
                                label: (*label).into(),
                                detail: hint
                                    .and_then(|command| command.hint(cx))
                                    .unwrap_or_default(),
                                path: None,
                                command: Some(*command),
                            },
                        )
                    })
                })
                .collect();
            commands.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            self.rows = commands.into_iter().map(|(_, row)| row).collect();
            self.active = self.active.min(self.rows.len().saturating_sub(1));
            self.scroll.scroll_to_item(self.active);
            cx.notify();
            return;
        }
        let Some(index) = self.index.clone() else {
            self.rank_gate.reset();
            self.rows.clear();
            self.active = 0;
            cx.notify();
            return;
        };
        let flag = self.rank_gate.reset();
        let check = flag.clone();
        let work = cx.background_executor().spawn(async move {
            search::rank_files(&index, &query, 80, Some(&flag))
                .into_iter()
                .map(|file| Row {
                    label: file.name().to_owned(),
                    detail: file.relative().to_owned(),
                    path: Some(index.full_path(file)),
                    command: None,
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let rows = work.await;
            if check.load(Ordering::Acquire) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.rows = rows;
                this.active = this.active.min(this.rows.len().saturating_sub(1));
                this.scroll.scroll_to_item(this.active);
                cx.notify();
            });
        })
        .detach();
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.active =
                (self.active as isize + delta).rem_euclid(self.rows.len() as isize) as usize;
            self.scroll.scroll_to_item(self.active);
            cx.notify();
        }
    }
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.search.read(cx).is_composing() {
            return;
        }
        if let Some(row) = self.rows.get(ix) {
            if let Some(path) = &row.path {
                cx.emit(Picked::File(path.clone()));
            } else if let Some(command) = row.command {
                cx.emit(Picked::Command(command));
            }
        }
    }
}
impl Render for QuickOpen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                div()
                    .id(("quick-open-row", ix))
                    .role(Role::ListItem)
                    .aria_label(row.detail.clone())
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .flex()
                    .gap_2p5()
                    .items_center()
                    .bg(if self.active == ix {
                        content(0.1)
                    } else {
                        content(0.)
                    })
                    .hover(|s| s.bg(content(0.07)))
                    .child(if row.path.is_some() {
                        crate::file_icons::file_type_icon(&row.label, false, false, 18.)
                    } else {
                        icon("sparkles", 16.).into_any_element()
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(div().truncate().child(row.label.clone()))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(content(0.4))
                                    .truncate()
                                    .child(row.detail.clone()),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx)))
                    .into_any_element()
            })
            .collect();
        div()
            .id("quick-open")
            .role(Role::Dialog)
            .aria_label("Go to file or run a command")
            .w_full()
            .flex()
            .flex_col()
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Submit, _, cx| {
                this.pick(this.active, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|_, _: &crate::ui::DismissMenu, _, cx| {
                cx.emit(Picked::Dismiss);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(content(0.08))
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(icon("search", 16.).text_color(content(0.5)))
                    .child(div().flex_1().min_w_0().child(self.search.clone())),
            )
            .child(
                div()
                    .id("quick-open-results")
                    .role(Role::ListBox)
                    .aria_label("Results")
                    .p_1p5()
                    .max_h(px(380.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .when(self.rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_3()
                                .py_6()
                                .text_size(px(13.))
                                .text_color(content(0.45))
                                .child(if self.loading {
                                    "Loading project files…".to_owned()
                                } else {
                                    self.error.clone().unwrap_or_else(|| "No results".into())
                                }),
                        )
                    }),
            )
            .child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(content(0.07))
                    .text_size(px(10.))
                    .text_color(content(0.35))
                    .child("↑ ↓ navigate    ↵ open    Esc close    > commands"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn quick_open_shares_project_index_and_ranks_files_and_commands(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-quick-open-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/needle_file.rs"), "fn main() {}").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let shared = monocode_core::files::project_index(&cwd, None).unwrap();

        let window = cx.update(|cx| {
            input::bind(cx);
            crate::shell::bind_keys(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| QuickOpen::new(cwd.clone(), false, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |picker, _, cx| {
                assert!(!picker.loading);
                assert!(Arc::ptr_eq(&shared, picker.index.as_ref().unwrap()));
                picker
                    .search
                    .update(cx, |i, cx| i.set_text("needle".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |picker, _, cx| {
                assert_eq!(picker.rows.len(), 1);
                assert_eq!(picker.rows[0].label, "needle_file.rs");
                picker
                    .search
                    .update(cx, |i, cx| i.set_text(">settings".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |picker, _, _| {
                assert_eq!(picker.rows[0].label, "Open settings");
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
