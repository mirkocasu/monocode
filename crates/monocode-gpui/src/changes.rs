//! The Changes panel of the inset layout: the Changes header with branch
//! actions, the commit box, sync and pull-request actions, and the staged
//! and unstaged files as a list or a tree. Every Git call runs off-thread,
//! one mutation at a time per checkout.
use crate::fs_watch::Touched;
use crate::git_actions::{
    HarnessChoice, confirm, create_pr_blocking, discard_question, fail, generate_commit_message,
    pick_text_harness,
};
use crate::ui::AnchorSlot;
use crate::ui::icon;
use crate::{
    file_icons::file_type_icon,
    git_status::{FileStatus, ProjectGit, checkout},
    input::{self, Input},
    popover::{Align, Anchor, Menu, MenuAction, MenuEvent, MenuItem, MenuStyle, menu_popover},
    theme::*,
    ui::*,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FontWeight, Hsla, Role, SharedString,
    Subscription, Task, Window, div, prelude::*, px, uniform_list,
};
use monocode_core::util::paths::basename;
use monocode_core::{
    provider::Kind,
    scm::{self, ChangedFile, DiffIndex, Pr},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Window activation reads the pull request again once its status is this old.
const PR_TTL: Duration = Duration::from_secs(30);
const ROW: f32 = 28.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangesView {
    #[default]
    List,
    Tree,
}
pub(crate) enum ChangesEvent {
    View(ChangesView),
    /// A file's review, or all of one side's when `path` is None.
    OpenDiff {
        cwd: String,
        path: Option<String>,
        staged: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Kind2 {
    Staged,
    Unstaged,
}
impl Kind2 {
    fn key(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum FileAction {
    Stage,
    Unstage,
    Discard,
}
/// A push or a pull request moved remote refs only.
const REFS: Touched = Touched {
    entries: false,
    content: false,
    index: false,
    refs: true,
};
impl FileAction {
    /// What the action did to the checkout, so views reread only what they show.
    fn touched(self) -> Touched {
        match self {
            Self::Stage | Self::Unstage => Touched {
                index: true,
                ..Default::default()
            },
            Self::Discard => Touched {
                entries: true,
                content: true,
                ..Default::default()
            },
        }
    }
}

/// One 28px line of the scrolling list.
#[derive(Clone)]
enum Line {
    Section(Kind2),
    File {
        kind: Kind2,
        file: usize,
        depth: Option<usize>,
    },
    Dir {
        kind: Kind2,
        path: String,
        name: String,
        depth: usize,
        status: Option<FileStatus>,
        open: bool,
    },
}

#[derive(Default)]
struct ChangeDir {
    name: String,
    path: String,
    dirs: Vec<ChangeDir>,
    files: Vec<usize>,
    status: Option<FileStatus>,
}
/// Folders first, names compared the way a file manager sorts them, and a
/// status shared by every descendant.
fn build_tree(files: &[ChangedFile], members: &[usize]) -> ChangeDir {
    let mut root = ChangeDir::default();
    for &ix in members {
        let segments: Vec<&str> = files[ix].relative.split('/').collect();
        let mut node = &mut root;
        for segment in &segments[..segments.len() - 1] {
            let path = if node.path.is_empty() {
                segment.to_string()
            } else {
                format!("{}/{segment}", node.path)
            };
            let pos = match node.dirs.iter().position(|d| d.path == path) {
                Some(pos) => pos,
                None => {
                    node.dirs.push(ChangeDir {
                        name: segment.to_string(),
                        path,
                        ..Default::default()
                    });
                    node.dirs.len() - 1
                }
            };
            node = &mut node.dirs[pos];
        }
        node.files.push(ix);
    }
    sort_dir(&mut root, files);
    root
}
fn locale_key(s: &str) -> (String, String) {
    (s.to_lowercase(), s.to_owned())
}
fn sort_dir(dir: &mut ChangeDir, files: &[ChangedFile]) -> Option<FileStatus> {
    dir.dirs.sort_by_key(|d| locale_key(&d.name));
    dir.files
        .sort_by_key(|&ix| locale_key(&basename(&files[ix].relative)));
    let mut status: Option<FileStatus> = None;
    let mut mixed = false;
    let mut merge = |next: Option<FileStatus>| match (next, &status) {
        (None, _) => mixed = true,
        (Some(n), None) => status = Some(n),
        (Some(n), Some(s)) if n != *s => mixed = true,
        _ => {}
    };
    for child in &mut dir.dirs {
        merge(sort_dir(child, files));
    }
    for &ix in &dir.files {
        merge(Some(FileStatus::parse(&files[ix].status)));
    }
    dir.status = if mixed { None } else { status };
    dir.status
}
fn dirname(relative: &str) -> &str {
    match relative.rfind('/') {
        Some(i) if i > 0 => &relative[..i],
        _ => "",
    }
}
/// What the list says in place of files: loading, why the first read failed,
/// or that nothing changed.
fn placeholder(index: Option<&DiffIndex>, error: Option<&str>) -> Option<String> {
    match index {
        None => Some(error.map_or("Loading changes…".to_owned(), |error| {
            format!("Could not read changes: {error}")
        })),
        Some(i) if i.files.is_empty() => Some(if i.ahead > 0 || i.behind > 0 {
            sync_status_label(i)
        } else {
            "No uncommitted changes".into()
        }),
        _ => None,
    }
}
/// Shown above the kept snapshot when a refresh fails after a previous read
/// succeeded (a failed initial read is already shown by [`placeholder`]).
fn refresh_error(index: Option<&DiffIndex>, error: Option<&str>) -> Option<String> {
    index
        .and(error)
        .map(|error| format!("Git status failed: {error}"))
}
fn sync_status_label(index: &DiffIndex) -> String {
    let plural = |n: i64| if n == 1 { "" } else { "s" };
    if index.ahead > 0 && index.behind > 0 {
        format!(
            "Diverged from {}",
            index.upstream.as_deref().unwrap_or("upstream")
        )
    } else if index.ahead > 0 {
        format!("{} unpushed commit{}", index.ahead, plural(index.ahead))
    } else if index.behind > 0 {
        format!("{} incoming commit{}", index.behind, plural(index.behind))
    } else {
        "No files".into()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MenuKind {
    Branch,
    Commit,
}
struct OpenMenu {
    kind: MenuKind,
    menu: Entity<Menu>,
    _events: Subscription,
}

pub(crate) struct Changes {
    git: Entity<ProjectGit>,
    cwd: String,
    enabled: bool,
    pub(crate) text_provider: Kind,
    message: Entity<Input>,
    amend: Option<(Option<String>, Option<String>)>,
    busy: Option<String>,
    status: Option<String>,
    status_clear: Option<Task<()>>,
    pr: Option<Pr>,
    pr_branch: Option<String>,
    pr_request: u64,
    /// The checkout and branch of the last pull request read, and its start.
    pr_read: Option<(String, Option<String>, Instant)>,
    generate_cancel: Option<Arc<AtomicBool>>,
    staged_open: bool,
    changes_open: bool,
    view: ChangesView,
    collapsed: HashSet<String>,
    selected: Option<(String, Kind2)>,
    /// The row under the pointer, which shows its actions. Kept as state
    /// rather than a group-hover `display`, so layout and paint always agree.
    hovered: Option<usize>,
    lines: Vec<Line>,
    /// `lines` predate the current snapshot: the panel was hidden when it came.
    stale: bool,
    menu: Option<OpenMenu>,
    branch_anchor: AnchorSlot,
    commit_anchor: AnchorSlot,
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<ChangesEvent> for Changes {}

impl Changes {
    pub(crate) fn new(
        git: Entity<ProjectGit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let message = cx.new(|cx| Input::textarea(cx).label("Commit message"));
        // Every new snapshot notifies; GitChanged alone carries nothing new.
        let subscriptions = vec![
            cx.observe(&git, |this, _, cx| this.index_changed(cx)),
            cx.subscribe(&message, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.subscribe_in(
                &message,
                window,
                |this, _, _: &input::Submitted, window, cx| this.commit(false, false, window, cx),
            ),
        ];
        let mut this = Self {
            git,
            cwd: String::new(),
            enabled: false,
            text_provider: Kind::Claude,
            message,
            amend: None,
            busy: None,
            status: None,
            status_clear: None,
            pr: None,
            pr_branch: None,
            pr_request: 0,
            pr_read: None,
            generate_cancel: None,
            staged_open: true,
            changes_open: true,
            view: ChangesView::List,
            collapsed: HashSet::new(),
            selected: None,
            hovered: None,
            lines: Vec::new(),
            stale: false,
            menu: None,
            branch_anchor: AnchorSlot::default(),
            commit_anchor: AnchorSlot::default(),
            _subscriptions: subscriptions,
        };
        this.set_amend(None, cx);
        this.rebuild(cx);
        this
    }
    pub(crate) fn set_view(&mut self, view: ChangesView, cx: &mut Context<Self>) {
        self.view = view;
        self.rebuild(cx);
    }
    pub(crate) fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            let request = self.pr_request;
            self.index_changed(cx);
            if self.pr_request == request {
                self.refresh_pr(cx);
            }
        }
    }
    /// Whether closing the view would lose something: a commit message being
    /// written or amended, or a git action still running.
    pub(crate) fn holds_work(&self, cx: &App) -> bool {
        self.busy.is_some()
            || self.amend.is_some()
            || !self.message.read(cx).text().trim().is_empty()
    }
    #[cfg(test)]
    pub(crate) fn write_message(&mut self, text: &str, cx: &mut Context<Self>) {
        self.message
            .update(cx, |m, cx| m.set_text(text.to_owned(), cx));
    }
    pub(crate) fn resume(&mut self, cx: &mut Context<Self>) {
        if self.enabled {
            self.refresh_pr(cx);
        }
    }
    fn index(&self, cx: &App) -> Option<Arc<DiffIndex>> {
        self.git.read(cx).index.clone()
    }
    fn set_amend(
        &mut self,
        amend: Option<(Option<String>, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        let (label, verb) = if amend.is_some() {
            ("Amend message", "amend")
        } else {
            ("Message", "commit")
        };
        let placeholder = match self.message.read(cx).submit_hint(cx) {
            Some(keys) => format!("{label} ({keys} to {verb})"),
            None => label.into(),
        };
        self.amend = amend;
        self.message
            .update(cx, |m, cx| m.set_placeholder(placeholder, cx));
    }
    fn index_changed(&mut self, cx: &mut Context<Self>) {
        let git = self.git.read(cx);
        let project = git.project().to_owned();
        if project != self.cwd {
            // Checkouts don't share drafts or in-flight generation.
            self.cwd = project;
            self.cancel_generate();
            self.set_amend(None, cx);
            self.pr = None;
            self.pr_branch = None;
            self.selected = None;
            self.message
                .update(cx, |m, cx| m.set_text(String::new(), cx));
        }
        let index = self.git.read(cx).index.clone();
        if let Some((branch, head)) = &self.amend
            && (index.as_ref().map(|i| &i.branch) != Some(branch)
                || index.as_ref().map(|i| &i.head) != Some(head))
        {
            self.set_amend(None, cx);
            self.message
                .update(cx, |m, cx| m.set_text(String::new(), cx));
        }
        if !self.enabled {
            // set_enabled catches up when the panel is shown, and render when
            // the panel is drawn first, as while the right panel slides in.
            self.stale = true;
            cx.notify();
            return;
        }
        let branch = index.as_ref().and_then(|i| i.branch.clone());
        if branch != self.pr_branch {
            self.pr_branch = branch;
            self.load_pr(cx);
        }
        self.rebuild(cx);
    }
    /// The pull request for the current branch, unless it was read lately.
    fn refresh_pr(&mut self, cx: &mut Context<Self>) {
        let branch = self
            .git
            .read(cx)
            .index
            .as_ref()
            .and_then(|i| i.branch.clone());
        let fresh = self.pr_read.as_ref().is_some_and(|(cwd, read, at)| {
            *cwd == self.cwd && *read == branch && at.elapsed() < PR_TTL
        });
        if !fresh {
            self.load_pr(cx);
        }
    }
    fn load_pr(&mut self, cx: &mut Context<Self>) {
        self.pr_request += 1;
        let request = self.pr_request;
        let branch = self
            .git
            .read(cx)
            .index
            .as_ref()
            .and_then(|i| i.branch.clone());
        if checkout(&self.cwd).is_none() || branch.is_none() {
            self.pr = None;
            self.pr_read = None;
            return;
        }
        self.pr_read = Some((self.cwd.clone(), branch, Instant::now()));
        let path = PathBuf::from(&self.cwd);
        let work = cx
            .background_executor()
            .spawn(async move { scm::pr_status(&path) });
        cx.spawn(async move |this, cx| {
            let pr = work.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                if this.pr_request == request {
                    this.pr = pr;
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn staged_unstaged(index: Option<&DiffIndex>) -> (Vec<usize>, Vec<usize>) {
        let files = index.map_or(&[][..], |i| &i.files[..]);
        (
            (0..files.len()).filter(|&i| files[i].staged).collect(),
            // A tracked change in neither section would count but never show.
            (0..files.len())
                .filter(|&i| files[i].unstaged || !files[i].staged)
                .collect(),
        )
    }
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.build_lines(cx);
        cx.notify();
    }
    fn build_lines(&mut self, cx: &App) {
        self.stale = false;
        let index = self.git.read(cx).index.clone();
        let (staged, unstaged) = Self::staged_unstaged(index.as_deref());
        let files = index.as_ref().map_or(&[][..], |i| &i.files[..]);
        let mut lines = Vec::new();
        for (kind, members, open) in [
            (Kind2::Staged, &staged, self.staged_open),
            (Kind2::Unstaged, &unstaged, self.changes_open),
        ] {
            if members.is_empty() {
                continue;
            }
            lines.push(Line::Section(kind));
            if !open {
                continue;
            }
            match self.view {
                ChangesView::List => lines.extend(members.iter().map(|&file| Line::File {
                    kind,
                    file,
                    depth: None,
                })),
                ChangesView::Tree => {
                    let tree = build_tree(files, members);
                    self.push_dir(&tree, kind, 0, &mut lines);
                }
            }
        }
        // The pointer may rest on the same row after a rebuild, and GPUI
        // reports hover only when it changes.
        self.hovered = self.hovered.filter(|&ix| ix < lines.len());
        self.lines = lines;
    }
    fn push_dir(&self, dir: &ChangeDir, kind: Kind2, depth: usize, lines: &mut Vec<Line>) {
        for child in &dir.dirs {
            let open = !self
                .collapsed
                .contains(&format!("{}:{}", kind.key(), child.path));
            lines.push(Line::Dir {
                kind,
                path: child.path.clone(),
                name: child.name.clone(),
                depth,
                status: child.status,
                open,
            });
            if open {
                self.push_dir(child, kind, depth + 1, lines);
            }
        }
        lines.extend(dir.files.iter().map(|&file| Line::File {
            kind,
            file,
            depth: Some(depth),
        }));
    }

    fn set_status(&mut self, text: &str, cx: &mut Context<Self>) {
        self.status = Some(text.into());
        self.status_clear = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |this, cx| {
                this.status = None;
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn mutated(&mut self, touched: Touched, cx: &mut Context<Self>) {
        self.git.update(cx, |git, cx| git.changed(touched, cx));
    }
    /// Runs `work` against the checkout with `busy` held, then rereads what
    /// it `touched`.
    fn run_git(
        &mut self,
        busy: String,
        touched: Touched,
        work: impl Fn(PathBuf) -> Result<(), String> + Send + 'static,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(busy);
        cx.notify();
        let path = PathBuf::from(&self.cwd);
        let task = cx
            .background_executor()
            .spawn(async move { crate::git_status::mutate(&path, || work(path.clone())) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                this.mutated(touched, cx);
                match result {
                    Ok(()) => then(this, window, cx),
                    Err(error) => fail(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_file(
        &mut self,
        file: ChangedFile,
        action: FileAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        let relative = file.relative.clone();
        let start = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            this.run_git(
                relative.clone(),
                action.touched(),
                move |path| match action {
                    FileAction::Stage => scm::stage_file(&path, &relative),
                    FileAction::Unstage => scm::unstage_file(&path, &relative),
                    FileAction::Discard => scm::discard_file(&path, &relative),
                },
                |_, _, _| {},
                window,
                cx,
            );
        };
        if action != FileAction::Discard {
            start(self, window, cx);
            return;
        }
        let (question, ok) = discard_question(&file);
        let ask = confirm(question, ok, true, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if ask.await {
                let _ = this.update_in(cx, start);
            }
        })
        .detach();
    }
    fn run_all(&mut self, action: FileAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let key = match action {
            FileAction::Stage => "stage",
            FileAction::Unstage => "unstage",
            FileAction::Discard => "discard",
        };
        let start = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            this.run_git(
                key.into(),
                action.touched(),
                move |path| match action {
                    FileAction::Stage => scm::stage_all(&path),
                    FileAction::Unstage => scm::unstage_all(&path),
                    FileAction::Discard => scm::discard_all(&path),
                },
                |_, _, _| {},
                window,
                cx,
            );
        };
        if action != FileAction::Discard {
            start(self, window, cx);
            return;
        }
        let index = self.index(cx);
        let (_, unstaged) = Self::staged_unstaged(index.as_deref());
        let Some(index) = index.filter(|_| !unstaged.is_empty()) else {
            return;
        };
        let n = unstaged.len();
        let (message, ok) = if n == 1 {
            discard_question(&index.files[unstaged[0]])
        } else {
            (
                format!("Discard all unstaged changes in {n} files? This cannot be undone."),
                "Discard",
            )
        };
        let ask = confirm(message, ok, true, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if ask.await {
                let _ = this.update_in(cx, start);
            }
        })
        .detach();
    }
    fn run_folder(
        &mut self,
        relative: String,
        stage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = format!("{}:{relative}", if stage { "stage" } else { "unstage" });
        self.run_git(
            key,
            FileAction::Stage.touched(),
            move |path| {
                if stage {
                    scm::stage_file(&path, &relative)
                } else {
                    scm::unstage_file(&path, &relative)
                }
            },
            |_, _, _| {},
            window,
            cx,
        );
    }

    fn pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.index(cx);
        if !index.is_some_and(|i| i.remote.is_some() && i.upstream.is_some()) {
            return;
        }
        self.status = None;
        self.run_git(
            "pull".into(),
            Touched::EVERYTHING,
            |path| scm::pull(&path),
            |this, _, cx| this.set_status("Pull complete", cx),
            window,
            cx,
        );
    }
    fn cancel_generate(&mut self) {
        if let Some(cancel) = self.generate_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
            if self.busy.as_deref() == Some("generate") {
                self.busy = None;
            }
        }
    }
    /// What pick_text_harness chooses from: the conversation's provider and
    /// the background model picked in Settings. Resolving them stats files, so
    /// it runs with the work it is for.
    fn text_harness(&self, cx: &App) -> HarnessChoice {
        let chosen = cx
            .try_global::<crate::settings::Preferences>()
            .and_then(|p| p.background_text_model());
        (self.text_provider, chosen)
    }
    fn generate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_files = self.index(cx).is_some_and(|i| !i.files.is_empty());
        if !has_files || self.busy.is_some() || self.generate_cancel.is_some() {
            return;
        }
        let (preferred, chosen) = self.text_harness(cx);
        let outside = crate::outside::get(cx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.generate_cancel = Some(cancel.clone());
        self.busy = Some("generate".into());
        cx.notify();
        let cwd = PathBuf::from(&self.cwd);
        let flag = cancel.clone();
        let work = cx.background_executor().spawn(async move {
            let Some(harness) = pick_text_harness(outside.as_deref(), preferred, chosen) else {
                return Err("No provider CLI is installed to write a commit message.".to_owned());
            };
            generate_commit_message(harness, cwd, flag)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                this.generate_cancel = None;
                this.busy = None;
                match result {
                    Ok(message) => this.message.update(cx, |m, cx| m.replace_all(message, cx)),
                    Err(error) => fail(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn toggle_amend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.amend.take().is_some() {
            cx.notify();
            return;
        }
        let path = PathBuf::from(&self.cwd);
        let work = cx
            .background_executor()
            .spawn(async move { scm::head_message(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(head) => {
                    if this.message.read(cx).text().trim().is_empty() {
                        this.message.update(cx, |m, cx| m.replace_all(head, cx));
                    }
                    let index = this.index(cx);
                    this.set_amend(
                        Some((
                            index.as_ref().and_then(|i| i.branch.clone()),
                            index.and_then(|i| i.head.clone()),
                        )),
                        cx,
                    );
                    cx.notify();
                }
                Err(error) => fail(error, window, cx),
            });
        })
        .detach();
    }

    fn can_commit(&self, cx: &App) -> bool {
        let index = self.git.read(cx).index.as_deref();
        let staged = index.is_some_and(|i| i.files.iter().any(|f| f.staged));
        (staged || self.amend.is_some())
            && !self.message.read(cx).text().trim().is_empty()
            && self.busy.is_none()
    }
    fn on_default(index: Option<&DiffIndex>) -> bool {
        index.is_some_and(|i| i.branch.is_some() && i.branch == i.default_branch)
    }
    fn commit(&mut self, push: bool, create_pr: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_commit(cx) {
            return;
        }
        let index = self.index(cx);
        let mut questions = Vec::new();
        if (push || create_pr)
            && Self::on_default(index.as_deref())
            && let Some(branch) = index.as_ref().and_then(|i| i.branch.clone())
        {
            questions.push((
                if create_pr {
                    format!("Create a pull request from default branch \"{branch}\"?")
                } else {
                    format!("Push to default branch \"{branch}\"?")
                },
                "OK",
            ));
        }
        if self.amend.is_some() && index.as_ref().is_some_and(|i| i.head_pushed) {
            questions.push((
                "Amend a commit that is already pushed? MonoCode cannot push the result. You will need a force push from the terminal.".into(),
                "Amend",
            ));
        }
        self.menu = None;
        cx.spawn_in(window, async move |this, cx| {
            for (question, ok) in questions {
                let Ok(ask) =
                    this.update_in(cx, |_, window, cx| confirm(question, ok, false, window, cx))
                else {
                    return;
                };
                if !ask.await {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.commit_now(push, create_pr, window, cx)
            });
        })
        .detach();
    }
    fn commit_now(
        &mut self,
        push: bool,
        create_pr: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = self.message.read(cx).text().to_string();
        let amend = self.amend.is_some();
        let pr = create_pr.then(|| self.text_harness(cx));
        self.run_git(
            if create_pr { "pr" } else { "commit" }.into(),
            Touched {
                index: true,
                refs: true,
                ..Default::default()
            },
            move |path| {
                crate::git_actions::commit_and_push(&path, &message, amend, push || create_pr)
            },
            move |this, window, cx| {
                this.set_amend(None, cx);
                this.message
                    .update(cx, |m, cx| m.set_text(String::new(), cx));
                if let Some(harness) = pr {
                    this.open_created_pr(harness, window, cx);
                }
            },
            window,
            cx,
        );
    }
    /// Writes the pull request's text, runs `gh pr create`, then opens the
    /// browser.
    fn open_created_pr(
        &mut self,
        (preferred, chosen): HarnessChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = Some("pr".into());
        cx.notify();
        let cwd = PathBuf::from(&self.cwd);
        let outside = crate::outside::get(cx);
        let work = cx.background_executor().spawn(async move {
            create_pr_blocking(
                pick_text_harness(outside.as_deref(), preferred, chosen),
                &cwd,
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                this.mutated(REFS, cx);
                this.load_pr(cx);
                match result {
                    Ok(url) => cx.open_url(url.trim()),
                    Err(error) => fail(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_git(
            "sync".into(),
            Touched::EVERYTHING,
            |path| scm::sync(&path),
            |this, _, cx| this.load_pr(cx),
            window,
            cx,
        );
    }
    fn create_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.index(cx);
        let ahead = index.as_ref().is_some_and(|i| i.ahead > 0);
        let question = Self::on_default(index.as_deref()).then(|| {
            format!(
                "Create a pull request from default branch \"{}\"?",
                index
                    .as_ref()
                    .and_then(|i| i.branch.clone())
                    .unwrap_or_default()
            )
        });
        let harness = self.text_harness(cx);
        cx.spawn_in(window, async move |this, cx| {
            if let Some(question) = question {
                let Ok(ask) = this.update_in(cx, |_, window, cx| {
                    confirm(question, "OK", false, window, cx)
                }) else {
                    return;
                };
                if !ask.await {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if ahead {
                    this.run_git(
                        "pr".into(),
                        REFS,
                        |path| scm::push(&path),
                        move |this, window, cx| this.open_created_pr(harness, window, cx),
                        window,
                        cx,
                    );
                } else {
                    this.open_created_pr(harness, window, cx);
                }
            });
        })
        .detach();
    }

    fn open_menu(&mut self, kind: MenuKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|m| m.kind == kind) {
            self.menu = None;
            cx.notify();
            return;
        }
        self.menu = None;
        let index = self.index(cx);
        let items: Vec<MenuItem> = match kind {
            MenuKind::Branch => {
                let can_pull = index
                    .as_ref()
                    .is_some_and(|i| i.remote.is_some() && i.upstream.is_some());
                let pulling = self.busy.as_deref() == Some("pull");
                vec![
                    MenuAction::new("pull", if pulling { "Pulling…" } else { "Pull" })
                        .icon(if pulling { "loader" } else { "refresh-cw" })
                        .disabled(self.busy.is_some() || !can_pull)
                        .into(),
                ]
            }
            MenuKind::Commit => {
                let (can_push, can_push_pr) = self.push_options(cx);
                vec![
                    MenuAction::new("push", "Commit & Push")
                        .disabled(!can_push)
                        .into(),
                    MenuAction::new("push-pr", "Commit, Push & Create PR")
                        .disabled(!can_push_pr)
                        .into(),
                    MenuItem::Separator,
                    MenuAction::new("amend", "Amend Last Commit")
                        .checked(self.amend.is_some())
                        .into(),
                ]
            }
        };
        let (label, width) = match kind {
            MenuKind::Branch => ("Branch actions", 144.),
            MenuKind::Commit => ("Commit options", 192.),
        };
        let menu = cx.new(|cx| {
            Menu::new(label, items, window, cx)
                .width(width)
                .style(MenuStyle::Git)
        });
        let events = cx.subscribe_in(
            &menu,
            window,
            move |this, _, event: &MenuEvent, window, cx| {
                this.menu = None;
                if let MenuEvent::Picked(id, _) = event {
                    match id.as_ref() {
                        "pull" => this.pull(window, cx),
                        "push" => this.commit(true, false, window, cx),
                        "push-pr" => this.commit(true, true, window, cx),
                        "amend" => this.toggle_amend(window, cx),
                        _ => {}
                    }
                }
                cx.notify();
            },
        );
        self.menu = Some(OpenMenu {
            kind,
            menu,
            _events: events,
        });
        cx.notify();
    }
    fn push_options(&self, cx: &App) -> (bool, bool) {
        let index = self.git.read(cx).index.as_deref();
        let has_remote = index.is_some_and(|i| i.remote.is_some());
        let diverged = index.is_some_and(|i| i.ahead > 0 && i.behind > 0);
        let head_pushed = index.is_some_and(|i| i.head_pushed);
        let can_push = self.can_commit(cx)
            && has_remote
            && !diverged
            && (self.amend.is_none() || !head_pushed);
        let open_pr = self.pr.as_ref().is_some_and(|p| p.state == "open");
        (can_push, can_push && !open_pr && !Self::on_default(index))
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let index = self.git.read(cx).index.clone();
        let busy = self.busy.is_some();
        let menu_open = self
            .menu
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Branch);
        let branch = index.as_ref().and_then(|i| i.branch.clone());
        let index = index.unwrap_or_default();
        pane_header("changes-header", "Changes")
            .when_some(branch.clone(), |d, branch| {
                d.child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(icon("git-branch-hi", 12.).text_color(content(0.5)))
                        .child(div().min_w_0().truncate().child(branch))
                        .when(index.ahead > 0, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .font_features(tabular())
                                    .text_size(px(11.))
                                    .text_color(content(0.4))
                                    .child(format!("↑{}", index.ahead)),
                            )
                        })
                        .when(index.behind > 0, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .font_features(tabular())
                                    .text_size(px(11.))
                                    .text_color(content(0.4))
                                    .child(format!("↓{}", index.behind)),
                            )
                        }),
                )
            })
            .when(branch.is_none(), |d| {
                d.child(div().flex_shrink_0().child("Changes"))
            })
            .when_some(self.status.clone(), |d, status| {
                d.child(
                    div()
                        .id("changes-status")
                        .role(Role::Status)
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(content(0.5))
                        .child(status),
                )
            })
            .child(div().ml_auto())
            .when(branch.is_some(), |d| {
                d.child(
                    div()
                        .id("branch-actions")
                        .role(Role::Button)
                        .aria_label("Branch actions")
                        .aria_expanded(menu_open)
                        .group("branch-actions")
                        .relative()
                        .size(px(24.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .child(self.branch_anchor.probe())
                        .when(busy, |d| d.opacity(0.4))
                        .when(menu_open, |d| d.bg(content(0.1)))
                        .when(!busy && !menu_open, |d| d.hover(|s| s.bg(content(0.05))))
                        .child(if self.busy.as_deref() == Some("pull") {
                            crate::ui::live::loader("loader", 14.).into_any_element()
                        } else {
                            icon("more-horizontal", 16.)
                                .text_color(content(if menu_open { 1. } else { 0.5 }))
                                .group_hover("branch-actions", |s| s.text_color(content(1.)))
                                .into_any_element()
                        })
                        .when(!busy, |d| {
                            d.on_click(cx.listener(|this, _, window, cx| {
                                this.open_menu(MenuKind::Branch, window, cx)
                            }))
                        }),
                )
            })
    }

    fn commit_box(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let index = self.git.read(cx).index.clone();
        let has_files = index.as_ref().is_some_and(|i| !i.files.is_empty());
        let generating = self.busy.as_deref() == Some("generate");
        let can_generate = has_files && self.busy.is_none();
        let can_commit = self.can_commit(cx);
        let amend = self.amend.is_some();
        let can_open_menu =
            index.as_ref().is_some_and(|i| i.branch.is_some()) && self.busy.is_none();
        let menu_open = self
            .menu
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Commit);
        // `bg-content` buttons with `text-background-base`, 40% when unavailable.
        let solid: Hsla = content(1.);
        let face = if can_commit { solid } else { content(0.4) };
        let ink = crate::theme::background_base();
        let generate_label = if generating {
            "Cancel commit message generation"
        } else {
            "Generate commit message"
        };
        div()
            .flex_shrink_0()
            .border_b_1()
            .border_color(stroke())
            .p_2()
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .w_full()
                            .rounded_md()
                            .bg(content(0.1))
                            .py_1()
                            .pl_2()
                            .pr_8()
                            .text_size(px(13.))
                            .line_height(px(20.))
                            .text_color(content(1.))
                            .when(self.busy.is_some(), |d| d.opacity(0.4))
                            .child(self.message.clone()),
                    )
                    .child(
                        div()
                            .id("generate-commit-message")
                            .role(Role::Button)
                            .aria_label(generate_label)
                            .group("generate")
                            .absolute()
                            .top_1()
                            .right_1()
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(content(0.1))
                            .when(!generating && !can_generate, |d| d.opacity(0.4))
                            .when(generating || can_generate, |d| {
                                d.hover(|s| s.bg(content(0.2)))
                            })
                            .child(if generating {
                                div()
                                    .relative()
                                    .size(px(14.))
                                    .child(
                                        div()
                                            .absolute()
                                            .group_hover("generate", |s| s.opacity(0.))
                                            .child(crate::ui::live::loader("loader", 14.)),
                                    )
                                    .child(
                                        icon("x", 14.)
                                            .absolute()
                                            .text_color(content(1.))
                                            .opacity(0.)
                                            .group_hover("generate", |s| s.opacity(1.)),
                                    )
                                    .into_any_element()
                            } else {
                                icon("wand", 12.).text_color(content(1.)).into_any_element()
                            })
                            .when(generating || can_generate, |d| {
                                d.on_click(cx.listener(move |this, _, window, cx| {
                                    if generating {
                                        this.cancel_generate();
                                        cx.notify();
                                    } else {
                                        this.generate(window, cx);
                                    }
                                }))
                            }),
                    ),
            )
            .child(
                div()
                    .relative()
                    .mt(px(6.))
                    .flex()
                    .child(self.commit_anchor.probe())
                    .child(
                        div()
                            .id("commit")
                            .role(Role::Button)
                            .aria_label(if amend { "Amend Commit" } else { "Commit" })
                            .h(px(28.))
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(6.))
                            .rounded_l_md()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .bg(face)
                            .text_color(ink)
                            .child(icon("check-2", 14.).text_color(ink))
                            .child(if amend { "Amend Commit" } else { "Commit" })
                            .when(can_commit, |d| {
                                d.on_click(cx.listener(|this, _, window, cx| {
                                    this.commit(false, false, window, cx)
                                }))
                            }),
                    )
                    .child(
                        div()
                            .id("commit-options")
                            .role(Role::Button)
                            .aria_label("Commit options")
                            .aria_expanded(menu_open)
                            .size(px(28.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_r_md()
                            .border_l_1()
                            .border_color(ink.opacity(0.1))
                            .bg(if menu_open { solid } else { face })
                            .when(can_open_menu && !menu_open, |d| {
                                d.hover(move |s| {
                                    s.bg(if can_commit { content(0.8) } else { solid })
                                })
                            })
                            .child(icon("chevron-down-2", 14.).text_color(ink))
                            .when(can_open_menu, |d| {
                                d.on_click(cx.listener(|this, _, window, cx| {
                                    this.open_menu(MenuKind::Commit, window, cx)
                                }))
                            }),
                    ),
            )
            .when_some(index, |d, index| d.child(self.sync_actions(&index, cx)))
    }

    fn sync_actions(&self, index: &DiffIndex, cx: &mut Context<Self>) -> AnyElement {
        if index.remote.is_none() {
            return div().into_any_element();
        }
        let busy = self.busy.is_some();
        let (ahead, behind) = (index.ahead, index.behind);
        let has_open_pr = self.pr.as_ref().is_some_and(|p| p.state == "open");
        let on_default = Self::on_default(Some(index));
        let diverged = ahead > 0 && behind > 0;
        let files = index.files.len();
        let can_publish = index.upstream.is_none();
        let can_sync = index.upstream.is_some() && (ahead > 0 || behind > 0);
        let can_create_pr = index.branch.is_some()
            && index.default_branch.is_some()
            && !has_open_pr
            && !on_default
            && !diverged
            && files == 0
            && index.ahead_of_default > 0
            && behind == 0;
        let can_view_pr = has_open_pr && self.pr.as_ref().is_some_and(|p| !p.url.is_empty());
        let show_create = !has_open_pr && !on_default;
        if !can_publish && !can_sync && !show_create && !has_open_pr {
            return div().into_any_element();
        }
        let dest = index.upstream.clone().unwrap_or_else(|| {
            format!(
                "{}/{}",
                index.remote.as_deref().unwrap_or("origin"),
                index.branch.as_deref().unwrap_or("HEAD")
            )
        });
        let syncing = self.busy.as_deref() == Some("sync");
        let plural = |n: i64| if n == 1 { "" } else { "s" };
        let sync_title = if syncing {
            "Synchronizing Changes...".to_owned()
        } else if can_publish {
            index.branch.as_ref().map_or("Publish Branch".into(), |b| {
                format!("Publish Branch \"{b}\"")
            })
        } else if behind > 0 && ahead > 0 {
            format!("Pull {behind} and push {ahead} commits between {dest}")
        } else if behind > 0 {
            format!("Pull {behind} commit{} from {dest}", plural(behind))
        } else {
            format!("Push {ahead} commit{} to {dest}", plural(ahead))
        };
        let button = |id: &'static str, title: String, enabled: bool| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(SharedString::from(title))
                .h(px(28.))
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .px_2()
                .rounded_md()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .bg(content(0.1))
                .text_color(content(1.))
                .when(!enabled, |d| d.opacity(0.4))
                .when(enabled, |d| d.hover(|s| s.bg(content(0.15))))
        };
        let glyph = |path: &'static str| icon(path, 14.).text_color(content(1.)).into_any_element();
        div()
            .mt(px(6.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .when(can_publish, |d| {
                d.child(
                    button("publish-branch", sync_title.clone(), !busy)
                        .child(if syncing {
                            crate::ui::live::loader("loader", 14.).into_any_element()
                        } else {
                            glyph("cloud-upload")
                        })
                        .child(div().min_w_0().truncate().child("Publish Branch"))
                        .when(!busy, |d| {
                            d.on_click(cx.listener(|this, _, window, cx| this.sync(window, cx)))
                        }),
                )
            })
            .when(!can_publish && can_sync, |d| {
                d.child(
                    button("sync-changes", sync_title.clone(), !busy)
                        .child(if syncing {
                            crate::ui::live::loader("refresh-cw", 14.).into_any_element()
                        } else {
                            glyph("refresh-cw")
                        })
                        .child(div().min_w_0().truncate().child("Sync Changes"))
                        .when(behind > 0, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .font_features(tabular())
                                    .text_color(content(0.55))
                                    .child(format!("↓{behind}")),
                            )
                        })
                        .when(ahead > 0, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .font_features(tabular())
                                    .text_color(content(0.55))
                                    .child(format!("↑{ahead}")),
                            )
                        })
                        .when(!busy, |d| {
                            d.on_click(cx.listener(|this, _, window, cx| this.sync(window, cx)))
                        }),
                )
            })
            .when(show_create, |d| {
                let title = index
                    .default_branch
                    .as_ref()
                    .map_or("Create pull request".to_owned(), |b| {
                        format!("Create a pull request into {b}")
                    });
                let enabled = can_create_pr && !busy;
                d.child(
                    button("create-pr", title, enabled)
                        .child(if self.busy.as_deref() == Some("pr") {
                            crate::ui::live::loader("loader", 14.).into_any_element()
                        } else {
                            glyph("git-pull-request")
                        })
                        .child("Create PR")
                        .when(enabled, |d| {
                            d.on_click(
                                cx.listener(|this, _, window, cx| this.create_pr(window, cx)),
                            )
                        }),
                )
            })
            .when(has_open_pr, |d| {
                let pr = self.pr.clone().unwrap_or(Pr {
                    number: 0,
                    title: String::new(),
                    url: String::new(),
                    state: String::new(),
                });
                let title = if pr.title.is_empty() {
                    "View pull request".to_owned()
                } else {
                    format!("View PR #{}: {}", pr.number, pr.title)
                };
                let enabled = can_view_pr && !busy;
                let url = pr.url.clone();
                d.child(
                    button("view-pr", title, enabled)
                        .child(glyph("external-link"))
                        .child(div().min_w_0().truncate().child(if pr.number > 0 {
                            format!("View PR #{}", pr.number)
                        } else {
                            "View PR".into()
                        }))
                        .when(enabled, |d| {
                            d.on_click(move |event, window, cx| {
                                crate::inbox::follow_link(&url, event, window, cx)
                            })
                        }),
                )
            })
            .into_any_element()
    }

    fn hover_line(&mut self, ix: usize, hovering: bool, cx: &mut Context<Self>) {
        let next = if hovering {
            Some(ix)
        } else if self.hovered == Some(ix) {
            None
        } else {
            self.hovered
        };
        if next != self.hovered {
            self.hovered = next;
            cx.notify();
        }
    }
    fn line(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let index = self.git.read(cx).index.clone();
        let files = index.as_ref().map_or(&[][..], |i| &i.files[..]);
        let busy = self.busy.is_some();
        match self.lines[ix].clone() {
            Line::Section(kind) => {
                let (title, open) = match kind {
                    Kind2::Staged => ("Staged Changes", self.staged_open),
                    Kind2::Unstaged => ("Changes", self.changes_open),
                };
                let count = files
                    .iter()
                    .filter(|f| match kind {
                        Kind2::Staged => f.staged,
                        Kind2::Unstaged => f.unstaged || !f.staged,
                    })
                    .count();
                let tree = self.view == ChangesView::Tree;
                let actions: Vec<(&'static str, &'static str, &'static str)> = match kind {
                    Kind2::Staged => vec![
                        ("open-all-staged", "Open All Changes", "file-diff"),
                        ("unstage-all", "Unstage All Changes", "minus-sign"),
                    ],
                    Kind2::Unstaged => vec![
                        ("open-all-unstaged", "Open All Changes", "file-diff"),
                        ("discard-all", "Discard All Changes", "undo"),
                        ("stage-all", "Stage All Changes", "plus"),
                    ],
                };
                div()
                    .h(px(ROW))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px(px(6.))
                    .child(
                        div()
                            .id(("section", ix))
                            .role(Role::Button)
                            .aria_label(title)
                            .aria_expanded(open)
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                icon(
                                    if open {
                                        "chevron-down"
                                    } else {
                                        "chevron-right"
                                    },
                                    14.,
                                )
                                .text_color(content(0.5)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(content(0.55))
                                    .child(title.to_uppercase()),
                            )
                            .child(
                                div()
                                    .ml_1()
                                    .h_4()
                                    .min_w_4()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(accent_color().opacity(0.8))
                                    .px_1()
                                    .text_size(px(8.))
                                    .text_color(white(1.))
                                    .child(count.to_string()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                match kind {
                                    Kind2::Staged => this.staged_open = !this.staged_open,
                                    Kind2::Unstaged => this.changes_open = !this.changes_open,
                                }
                                this.rebuild(cx);
                            })),
                    )
                    .child(
                        icon_action(
                            ("view", ix),
                            if tree { "View as List" } else { "View as Tree" },
                            if tree { "list-bullet" } else { "folder-tree" },
                            true,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.view = match this.view {
                                ChangesView::List => ChangesView::Tree,
                                ChangesView::Tree => ChangesView::List,
                            };
                            cx.emit(ChangesEvent::View(this.view));
                            this.rebuild(cx);
                        })),
                    )
                    .children(actions.into_iter().map(|(id, label, path)| {
                        icon_action(id, label, path, true)
                            .on_click(cx.listener(move |this, _, window, cx| match id {
                                "unstage-all" => this.run_all(FileAction::Unstage, window, cx),
                                "discard-all" => this.run_all(FileAction::Discard, window, cx),
                                "stage-all" => this.run_all(FileAction::Stage, window, cx),
                                _ => cx.emit(ChangesEvent::OpenDiff {
                                    cwd: this.cwd.clone(),
                                    path: None,
                                    staged: kind == Kind2::Staged,
                                }),
                            }))
                            .into_any_element()
                    }))
                    .into_any_element()
            }
            Line::Dir {
                kind,
                path,
                name,
                depth,
                status,
                open,
            } => {
                let key = format!("{}:{path}", kind.key());
                let stage = kind == Kind2::Unstaged;
                let folder = path.clone();
                div()
                    .id(("change-dir", ix))
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        this.hover_line(ix, *hovering, cx)
                    }))
                    .h(px(ROW))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(8. + depth as f32 * 12.))
                    .pr_2()
                    .text_color(content(1.))
                    .hover(|s| s.bg(content(0.05)))
                    .child(
                        div()
                            .id(("change-dir-toggle", ix))
                            .role(Role::TreeItem)
                            .aria_label(SharedString::from(path.clone()))
                            .aria_expanded(open)
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .size_4()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        icon(
                                            if open {
                                                "chevron-down"
                                            } else {
                                                "chevron-right"
                                            },
                                            14.,
                                        )
                                        .text_color(content(0.5)),
                                    ),
                            )
                            .child(file_type_icon(&name, true, open, 16.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(name.clone()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.collapsed.remove(&key) {
                                    this.collapsed.insert(key.clone());
                                }
                                this.rebuild(cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .map(|d| {
                                if self.hovered == Some(ix) {
                                    d.flex()
                                } else {
                                    d.hidden()
                                }
                            })
                            .items_center()
                            .child(
                                icon_action(
                                    ("dir-action", ix),
                                    format!(
                                        "{} Changes in {path}",
                                        if stage { "Stage" } else { "Unstage" }
                                    ),
                                    if stage { "plus" } else { "minus-sign" },
                                    !busy,
                                )
                                .when(!busy, |d| {
                                    d.on_click(cx.listener(move |this, _, window, cx| {
                                        this.run_folder(folder.clone(), stage, window, cx)
                                    }))
                                }),
                            ),
                    )
                    .child(
                        div()
                            .w(px(14.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(status.map_or(content(0.4), FileStatus::color)),
                            ),
                    )
                    .into_any_element()
            }
            Line::File { kind, file, depth } => {
                let Some(file) = files.get(file).cloned() else {
                    return div().h(px(ROW)).into_any_element();
                };
                let active = self
                    .selected
                    .as_ref()
                    .is_some_and(|(rel, k)| rel == &file.relative && *k == kind);
                let name = basename(&file.relative);
                let dir = if depth.is_some() {
                    ""
                } else {
                    dirname(&file.relative)
                };
                let relative = file.relative.clone();
                let open_path = file.path.clone();
                let can_open = FileStatus::parse(&file.status) != FileStatus::Deleted;
                let row_file = file.clone();
                let stage_file = file.clone();
                div()
                    .id(("change-row", ix))
                    .debug_selector(|| format!("change-row-{ix}"))
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        this.hover_line(ix, *hovering, cx)
                    }))
                    .h(px(ROW))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pr_2()
                    .map(|d| match depth {
                        Some(depth) => d.pl(px(8. + depth as f32 * 12.)),
                        None => d.pl_2(),
                    })
                    .text_color(content(1.))
                    .when(active, |d| d.bg(selection()))
                    .when(!active, |d| d.hover(|s| s.bg(content(0.05))))
                    .child(
                        div()
                            .id(("change-open", ix))
                            .role(Role::Button)
                            .aria_label(SharedString::from(file.relative.clone()))
                            .h_full()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when(depth.is_some(), |d| d.child(div().size_4().flex_shrink_0()))
                            .child(file_type_icon(&name, false, false, 16.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .items_baseline()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(name),
                                    )
                                    .when(!dir.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .ml(px(6.))
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.))
                                                .text_color(content(0.4))
                                                .child(dir.to_owned()),
                                        )
                                    }),
                            )
                            .when(can_open, |d| {
                                d.on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected = Some((relative.clone(), kind));
                                    cx.emit(ChangesEvent::OpenDiff {
                                        cwd: this.cwd.clone(),
                                        path: Some(open_path.clone()),
                                        staged: kind == Kind2::Staged,
                                    });
                                    cx.notify();
                                }))
                            }),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("change-row-actions-{ix}"))
                            .flex_shrink_0()
                            .items_center()
                            .map(|d| {
                                if active || self.hovered == Some(ix) {
                                    d.flex()
                                } else {
                                    d.hidden()
                                }
                            })
                            .when(kind == Kind2::Unstaged, |d| {
                                d.child(
                                    icon_action(("discard", ix), "Discard Changes", "undo", !busy)
                                        .when(!busy, |d| {
                                            d.on_click(cx.listener(move |this, _, window, cx| {
                                                this.run_file(
                                                    row_file.clone(),
                                                    FileAction::Discard,
                                                    window,
                                                    cx,
                                                )
                                            }))
                                        }),
                                )
                            })
                            .child(
                                icon_action(
                                    ("stage", ix),
                                    if kind == Kind2::Staged {
                                        "Unstage Changes"
                                    } else {
                                        "Stage Changes"
                                    },
                                    if kind == Kind2::Staged {
                                        "minus-sign"
                                    } else {
                                        "plus"
                                    },
                                    !busy,
                                )
                                .when(!busy, |d| {
                                    d.on_click(cx.listener(move |this, _, window, cx| {
                                        let action = if kind == Kind2::Staged {
                                            FileAction::Unstage
                                        } else {
                                            FileAction::Stage
                                        };
                                        this.run_file(stage_file.clone(), action, window, cx)
                                    }))
                                }),
                            ),
                    )
                    .child(
                        div()
                            .w(px(14.))
                            .flex_shrink_0()
                            .flex()
                            .justify_end()
                            .font_family(crate::fonts::mono())
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(FileStatus::parse(&file.status).color())
                            .child(FileStatus::parse(&file.status).letter()),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for Changes {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if checkout(&self.cwd).is_none() {
            return div()
                .px_3()
                .py_2()
                .text_size(px(12.))
                .text_color(content(0.5))
                .child("No project folder")
                .into_any_element();
        }
        if self.stale {
            self.build_lines(cx);
        }
        let index = self.git.read(cx).index.clone();
        let git = self.git.read(cx);
        let failed = index.is_none() && git.error().is_some();
        let empty = placeholder(index.as_deref(), git.error());
        let stale_error = refresh_error(index.as_deref(), git.error());
        let count = self.lines.len();
        let entity = cx.entity();
        let menu = self.menu.as_ref().map(|open| {
            let anchor = match open.kind {
                MenuKind::Branch => self.branch_anchor.clone(),
                MenuKind::Commit => self.commit_anchor.clone(),
            };
            menu_popover(&open.menu, Anchor::Slot(anchor), cx).align(Align::End)
        });
        div()
            .id("changes")
            .role(Role::TabPanel)
            .aria_label("Changes")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.header(cx))
            .child(self.commit_box(cx))
            .when_some(stale_error, |d, text| {
                d.child(
                    div()
                        .id("changes-refresh-error")
                        .role(Role::Alert)
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(content(0.08))
                        .text_size(px(11.))
                        .text_color(gpui::rgb(0xf87171))
                        .child(text)
                        .child(
                            div()
                                .id("retry-refresh-changes")
                                .mt_1()
                                .cursor_pointer()
                                .text_color(content(0.8))
                                .child("Retry")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.git.update(cx, |git, cx| git.reload(cx))
                                })),
                        ),
                )
            })
            .map(|d| match empty {
                Some(text) => d.child(
                    div().py_1().child(
                        div()
                            .px_3()
                            .py_2()
                            .text_size(px(12.))
                            .text_color(content(0.45))
                            .child(text)
                            .when(failed, |d| {
                                d.child(
                                    div()
                                        .id("retry-changes")
                                        .mt_1()
                                        .cursor_pointer()
                                        .text_color(content(0.8))
                                        .child("Retry")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.git.update(cx, |git, cx| git.reload(cx))
                                        })),
                                )
                            }),
                    ),
                ),
                None => d.child(
                    uniform_list("change-lines", count, move |range, _, cx| {
                        entity.update(cx, |this, cx| {
                            range.map(|ix| this.line(ix, cx)).collect::<Vec<_>>()
                        })
                    })
                    .py_1()
                    .flex_1()
                    .min_h_0(),
                ),
            })
            .children(menu)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Focusable;
    use std::sync::atomic::AtomicU64;

    struct Repo(PathBuf);
    impl Repo {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "monocode-changes-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&root).unwrap();
            let repo = Self(root);
            repo.git(&["init", "--quiet"]);
            // Commits made by the view read the repository's own config.
            for (key, value) in [
                ("user.name", "Test"),
                ("user.email", "test@example.com"),
                ("commit.gpgsign", "false"),
                ("core.hooksPath", "/dev/null"),
            ] {
                repo.git(&["config", key, value]);
            }
            repo
        }
        fn git(&self, args: &[&str]) -> String {
            let result = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .current_dir(&self.0)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8_lossy(&result.stdout).trim().to_owned()
        }
        fn cwd(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(
        project: String,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::WindowHandle<Changes>, Entity<ProjectGit>) {
        let mut git = None;
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            cx.open_window(Default::default(), |window, cx| {
                let project_git = cx.new(|cx| ProjectGit::new(project, cx));
                git = Some(project_git.clone());
                cx.new(|cx| Changes::new(project_git, window, cx))
            })
            .unwrap()
        });
        (window, git.unwrap())
    }

    fn snapshot(branch: &str, files: &[&str]) -> DiffIndex {
        DiffIndex {
            branch: Some(branch.into()),
            files: files.iter().map(|name| f(name, "modified")).collect(),
            ..Default::default()
        }
    }

    #[gpui::test]
    fn command_enter_in_the_message_commits_the_staged_files(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        std::fs::write(repo.0.join("notes.txt"), "first\n").unwrap();
        repo.git(&["add", "notes.txt"]);
        let (window, _) = open(repo.cwd(), cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |changes, window, cx| {
                changes
                    .message
                    .update(cx, |m, cx| m.set_text("Add notes".into(), cx));
                window.focus(&changes.message.focus_handle(cx), cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-enter"
        } else {
            "ctrl-enter"
        });
        visual.run_until_parked();
        assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "Add notes");
        window
            .update(visual, |changes, _, cx| {
                assert!(changes.message.read(cx).text().is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn staging_a_file_does_not_tell_the_views_that_refs_moved(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        std::fs::write(repo.0.join("notes.txt"), "first\n").unwrap();
        let (window, git) = open(repo.cwd(), cx);
        cx.run_until_parked();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _heard = cx.update({
            let events = events.clone();
            |cx| {
                cx.subscribe(&git, move |_, event: &crate::git_status::GitChanged, _| {
                    events.borrow_mut().push(*event)
                })
            }
        });
        let file = git
            .read_with(cx, |git, _| git.index.clone())
            .and_then(|index| index.files.first().cloned())
            .expect("the new file is listed");
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |changes, window, cx| {
                changes.run_file(file, FileAction::Stage, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .contains("notes.txt")
        );
        let events = events.borrow();
        assert!(
            events.iter().any(|event| event.status),
            "the stage is announced: {events:?}"
        );
        assert!(
            events.iter().all(|event| !event.refs),
            "a stage moves no branch, so History and the pickers keep what they read: {events:?}"
        );
    }

    #[gpui::test]
    fn row_actions_stay_under_a_resting_pointer_after_a_rebuild(cx: &mut gpui::TestAppContext) {
        let (window, git) = open("/nonexistent/monocode-changes-hover".into(), cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        set_index(&git, snapshot("main", &["a.rs", "b.rs"]), visual);
        window
            .update(visual, |changes, _, cx| changes.set_enabled(true, cx))
            .unwrap();
        visual.run_until_parked();
        let shown = |visual: &mut gpui::VisualTestContext| {
            visual
                .debug_bounds("change-row-actions-2")
                .is_some_and(|actions| actions.size.width > px(0.))
        };
        assert!(!shown(visual));
        let row = visual.debug_bounds("change-row-2").unwrap();
        visual.simulate_mouse_move(row.center(), None, Default::default());
        visual.run_until_parked();
        assert!(shown(visual));
        set_index(&git, snapshot("main", &["a.rs", "b.rs", "c.rs"]), visual);
        visual.run_until_parked();
        assert!(
            shown(visual),
            "the row under the pointer keeps its stage and discard buttons"
        );
    }

    fn set_index(git: &Entity<ProjectGit>, index: DiffIndex, cx: &mut gpui::TestAppContext) {
        git.update(cx, |git, cx| {
            git.index = Some(Arc::new(index));
            cx.notify();
        });
    }

    /// A pane that holds a Changes panel and draws it only when `drawn`.
    struct Holder {
        changes: Entity<Changes>,
        drawn: bool,
    }
    impl Render for Holder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .when(self.drawn, |d| d.child(self.changes.clone()))
        }
    }
    fn open_held(
        project: String,
        drawn: bool,
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::WindowHandle<Holder>,
        Entity<Changes>,
        Entity<ProjectGit>,
    ) {
        let mut held = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let git = cx.new(|cx| ProjectGit::new(project, cx));
                let changes = cx.new(|cx| Changes::new(git.clone(), window, cx));
                held = Some((changes.clone(), git));
                cx.new(|_| Holder { changes, drawn })
            })
            .unwrap()
        });
        let (changes, git) = held.unwrap();
        (window, changes, git)
    }

    #[gpui::test]
    fn a_hidden_panel_rebuilds_its_rows_only_when_shown(cx: &mut gpui::TestAppContext) {
        let (_window, changes, git) =
            open_held("/nonexistent/monocode-changes-hidden".into(), false, cx);
        cx.run_until_parked();
        set_index(&git, snapshot("main", &["a.rs", "b.rs"]), cx);
        cx.run_until_parked();
        changes.update(cx, |changes, cx| {
            assert!(changes.lines.is_empty(), "hidden: no rows were built");
            changes.set_enabled(true, cx);
            assert_eq!(changes.lines.len(), 3);
        });
    }

    #[gpui::test]
    fn a_panel_drawn_before_it_is_shown_lists_the_current_files(cx: &mut gpui::TestAppContext) {
        let (window, _changes, git) =
            open_held("/nonexistent/monocode-changes-sliding".into(), true, cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        set_index(&git, snapshot("main", &["a.rs", "b.rs"]), visual);
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("change-row-2").is_some(),
            "a panel still sliding in shows the files it will list once shown"
        );
    }

    #[gpui::test]
    fn window_activation_reuses_a_recent_pull_request_status(cx: &mut gpui::TestAppContext) {
        let (window, git) = open("/nonexistent/monocode-changes-pr".into(), cx);
        cx.run_until_parked();
        set_index(&git, snapshot("feature", &[]), cx);
        let read = window
            .update(cx, |changes, _, cx| {
                changes.set_enabled(true, cx);
                let read = changes.pr_request;
                changes.resume(cx);
                changes.set_enabled(false, cx);
                changes.set_enabled(true, cx);
                assert_eq!(
                    changes.pr_request, read,
                    "a fresh status is not fetched again"
                );
                read
            })
            .unwrap();
        set_index(&git, snapshot("other", &[]), cx);
        window
            .update(cx, |changes, _, cx| {
                assert_eq!(changes.pr_request, read + 1, "a new branch reads its own");
                changes.pr_read.as_mut().unwrap().2 -= PR_TTL;
                changes.resume(cx);
                assert_eq!(changes.pr_request, read + 2, "a stale status is read again");
            })
            .unwrap();
    }

    #[gpui::test]
    fn enabling_an_enabled_changes_panel_does_not_reload(cx: &mut gpui::TestAppContext) {
        let (window, git) = open("/nonexistent/monocode-changes-enabled".into(), cx);
        cx.run_until_parked();
        set_index(&git, snapshot("feature", &[]), cx);
        window
            .update(cx, |changes, _, cx| {
                changes.set_enabled(true, cx);
                let request = changes.pr_request;
                assert!(request > 0, "showing the panel read its status");
                changes.set_enabled(true, cx);
                assert_eq!(request, changes.pr_request);
                changes.set_enabled(false, cx);
                changes.set_enabled(false, cx);
                assert_eq!(request, changes.pr_request);
            })
            .unwrap();
    }
    #[gpui::test]
    fn the_commit_placeholder_follows_amend_and_the_submit_binding(cx: &mut gpui::TestAppContext) {
        let (mod_key, shifted, bound) = if cfg!(target_os = "macos") {
            ("⌘", "⌘⇧", "cmd")
        } else {
            ("Ctrl+", "Ctrl+Shift+", "ctrl")
        };
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            cx.open_window(Default::default(), |window, cx| {
                let git = cx.new(|cx| ProjectGit::new("~".into(), cx));
                cx.new(|cx| Changes::new(git, window, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |changes, _, cx| {
                let placeholder = |changes: &Changes, cx: &gpui::App| {
                    changes.message.read(cx).placeholder_text().to_string()
                };
                assert_eq!(
                    placeholder(changes, cx),
                    format!("Message ({mod_key}↩ to commit)")
                );
                changes.set_amend(Some((None, None)), cx);
                assert_eq!(
                    placeholder(changes, cx),
                    format!("Amend message ({mod_key}↩ to amend)")
                );
                changes.set_amend(None, cx);
                assert_eq!(
                    placeholder(changes, cx),
                    format!("Message ({mod_key}↩ to commit)")
                );
                cx.bind_keys([gpui::KeyBinding::new(
                    &format!("{bound}-shift-enter"),
                    crate::input::SubmitSecondary,
                    Some("Composer"),
                )]);
                changes.set_amend(None, cx);
                assert_eq!(
                    placeholder(changes, cx),
                    format!("Message ({shifted}↩ to commit)")
                );
            })
            .unwrap();
    }

    fn f(relative: &str, status: &str) -> ChangedFile {
        ChangedFile {
            path: format!("/r/{relative}"),
            relative: relative.into(),
            status: status.into(),
            additions: 0,
            deletions: 0,
            staged: false,
            unstaged: true,
        }
    }
    #[test]
    fn a_failed_first_read_says_why_instead_of_loading_forever() {
        assert_eq!(placeholder(None, None).as_deref(), Some("Loading changes…"));
        assert_eq!(
            placeholder(None, Some("host unreachable")).as_deref(),
            Some("Could not read changes: host unreachable")
        );
        let listed = DiffIndex {
            files: vec![f("a.rs", "modified")],
            ..Default::default()
        };
        assert_eq!(placeholder(Some(&listed), Some("stale error")), None);
        assert_eq!(
            refresh_error(Some(&listed), Some("stale error")).as_deref(),
            Some("Git status failed: stale error")
        );
        assert_eq!(refresh_error(None, Some("initial error")), None);
        assert_eq!(refresh_error(Some(&listed), None), None);
        assert_eq!(
            placeholder(Some(&DiffIndex::default()), None).as_deref(),
            Some("No uncommitted changes")
        );
        let unflagged = DiffIndex {
            files: vec![ChangedFile {
                staged: false,
                unstaged: false,
                ..f("orphan.rs", "modified")
            }],
            ..Default::default()
        };
        let (staged, unstaged) = Changes::staged_unstaged(Some(&unflagged));
        assert!(staged.is_empty());
        assert_eq!(unstaged, vec![0]);
    }
    #[test]
    fn tree_nests_sorts_and_rolls_status_up() {
        let files = vec![
            f("src/b.rs", "modified"),
            f("src/a.rs", "modified"),
            f("README.md", "added"),
            f("src/ui/x.rs", "untracked"),
        ];
        let tree = build_tree(&files, &[0, 1, 2, 3]);
        assert_eq!(tree.files, [2]);
        let src = &tree.dirs[0];
        assert_eq!(src.name, "src");
        assert_eq!(src.files, [1, 0]);
        assert_eq!(src.status, None);
        assert_eq!(src.dirs[0].status, Some(FileStatus::Untracked));
        assert_eq!(FileStatus::Untracked.letter(), "U");
        assert_eq!(dirname("a/b/c.rs"), "a/b");
        assert_eq!(dirname("c.rs"), "");
    }
}
