//! The project's Git status, shared by the right panel and the title bar:
//! the diff index, file statuses and diff stats over one off-thread reader.
//! Reads never overlap; a read requested meanwhile runs once the current one
//! returns, and only a changed snapshot notifies.
//!
//! A [`GitChanged`] says what changed, so a view that shows only branches
//! ignores a saved file and one that lists folders ignores a stage. What the
//! app last read of each checkout lives in [`registry`], and writes to a
//! checkout take turns through [`mutate`].
mod queue;
mod registry;

use crate::fs_watch::{self, Touched};
use crate::schedule::{self, JobId, Next, Rule};
use gpui::{Context, EventEmitter, Hsla, Task, rgb};
use monocode_core::scm::{self, DiffIndex, DiffStats};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) use queue::mutate;
pub(crate) use registry::{get, invalidate, is_linked, load, remember, worktree_label};

/// Without a file watcher, a shown status polls on this interval while the
/// app has focus.
const POLL: Duration = Duration::from_secs(2);
/// A remote checkout costs a host round trip per changed file each time, and
/// has no watcher to fall back from.
const REMOTE_POLL: Duration = Duration::from_secs(10);
/// Without a watcher, focus rereads a snapshot older than this.
const RESUME_TTL: Duration = Duration::from_secs(30);
/// A burst of writes settles into one read this long after the last.
const SETTLE: Duration = Duration::from_millis(300);

fn poll_interval(project: &str) -> Duration {
    if monocode_core::util::paths::is_remote_path(project) {
        REMOTE_POLL
    } else {
        POLL
    }
}

/// What a disk or Git change touched, for Changes, History, the Explorer and
/// the review to reread only what they show.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct GitChanged {
    /// The model now shows another checkout.
    pub project: bool,
    /// Files or folders appeared, vanished or moved: folder listings are stale.
    pub entries: bool,
    /// The changed-file list, a file's status or its diff inputs differ.
    pub status: bool,
    /// HEAD, a branch, a tag or the upstream moved.
    pub refs: bool,
}
impl GitChanged {
    fn of(touched: Touched) -> Self {
        Self {
            project: false,
            entries: touched.entries,
            status: touched.index,
            refs: touched.refs,
        }
    }
    fn any(self) -> bool {
        self.project || self.entries || self.status || self.refs
    }
}

/// How a file differs from HEAD. One reading shared by Changes, the
/// Explorer, the review and the phone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FileStatus {
    Modified,
    Added,
    Deleted,
    Untracked,
}
impl FileStatus {
    pub(crate) fn parse(status: &str) -> Self {
        match status {
            "added" => Self::Added,
            "deleted" => Self::Deleted,
            "untracked" => Self::Untracked,
            _ => Self::Modified,
        }
    }
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Untracked => "untracked",
        }
    }
    pub(crate) fn letter(self) -> &'static str {
        match self {
            Self::Untracked => "U",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Modified => "M",
        }
    }
    /// Which status a folder shows when its files differ: the most
    /// significant one.
    fn priority(self) -> u8 {
        match self {
            Self::Modified => 3,
            Self::Deleted => 2,
            Self::Added | Self::Untracked => 1,
        }
    }
    pub(crate) fn color(self) -> Hsla {
        match self {
            Self::Untracked => rgb(crate::ui::INFO).into(),
            Self::Added => crate::theme::diff_foreground(true),
            Self::Deleted => crate::theme::diff_foreground(false),
            Self::Modified => rgb(crate::ui::WARNING).into(),
        }
    }
    /// The Explorer reads an untracked file as a new one, where the change
    /// list sets it apart.
    pub(crate) fn tree_color(self) -> Hsla {
        match self {
            Self::Untracked => Self::Added.color(),
            other => other.color(),
        }
    }
}

#[derive(Default, Clone, PartialEq)]
pub(crate) struct StatusMap {
    pub files: HashMap<String, FileStatus>,
    pub dirs: HashMap<String, FileStatus>,
}
/// Each folder takes its most significant descendant status.
pub(crate) fn status_maps(index: &DiffIndex, root: &str) -> StatusMap {
    let mut map = StatusMap::default();
    for file in &index.files {
        let status = FileStatus::parse(&file.status);
        map.files.insert(file.path.clone(), status);
        let mut dir = parent(&file.path);
        while dir.len() > root.len() {
            let existing = map.dirs.get(dir).map_or(0, |s| s.priority());
            if status.priority() <= existing {
                break;
            }
            map.dirs.insert(dir.to_owned(), status);
            dir = parent(dir);
        }
    }
    map
}
fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

type Versions = HashMap<String, scm::FileDiffVersion>;

pub(crate) struct ProjectGit {
    /// The active session's working folder (its worktree, if it has one).
    project: String,
    pub index: Option<Arc<DiffIndex>>,
    pub statuses: StatusMap,
    versions: Option<Arc<Versions>>,
    /// Why the last read failed. Cleared by the next one that works.
    error: Option<String>,
    in_flight: bool,
    pending: bool,
    stats_loaded: Option<Instant>,
    /// The window is active: changes are read as they arrive.
    active: bool,
    /// What the watcher saw since the last read began.
    touched: Touched,
    /// Held across focus changes, so coming back to the window neither
    /// builds a new watch nor misses what happened meanwhile.
    watcher: Option<Task<()>>,
    /// The checkout cannot be watched: it is polled while the window is active.
    unwatched: bool,
    /// Polls an unwatched checkout; idle otherwise.
    poll: JobId,
    /// When the last read began, on the executor's clock.
    read_at: Option<Instant>,
    /// The next read also reads the upstream: the snapshot shown is of
    /// another checkout, or another model's.
    sync_due: bool,
}
impl EventEmitter<GitChanged> for ProjectGit {}

impl ProjectGit {
    pub(crate) fn new(project: String, cx: &mut Context<Self>) -> Self {
        let poll = schedule::every(cx, POLL, Rule::Active, |this: &mut Self, _, cx| {
            this.poll(cx)
        });
        let mut this = Self {
            project: String::new(),
            index: None,
            statuses: StatusMap::default(),
            versions: None,
            error: None,
            in_flight: false,
            pending: false,
            stats_loaded: None,
            active: false,
            touched: Touched::default(),
            watcher: None,
            unwatched: false,
            poll,
            read_at: None,
            sync_due: true,
        };
        this.set_project(project, cx);
        this
    }
    pub(crate) fn project(&self) -> &str {
        &self.project
    }
    pub(crate) fn available(&self) -> bool {
        checkout(&self.project).is_some()
    }
    pub(crate) fn stats(&self) -> Option<DiffStats> {
        self.index.as_deref().map(stats_of)
    }
    fn watched(&self) -> bool {
        self.watcher.is_some() && !self.unwatched
    }
    /// Nothing shows this checkout any more: unlike losing focus, this also
    /// lets the watch go, so a hidden surface holds no watcher. Turning
    /// polling on again watches anew and reads.
    pub(crate) fn stop_watching(&mut self) {
        self.active = false;
        self.watcher = None;
        self.unwatched = false;
    }
    /// The diff inputs of every changed file, once a read has returned them.
    pub(crate) fn versions(&self) -> Option<&Arc<Versions>> {
        self.versions.as_ref()
    }
    /// What the last read failed with, while no snapshot has loaded.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    /// The first frame of a switch already shows the new checkout's last
    /// snapshot, never the previous one's files and actions.
    pub(crate) fn set_project(&mut self, project: String, cx: &mut Context<Self>) {
        if project == self.project {
            return;
        }
        self.index = registry::index(&project);
        self.statuses = self
            .index
            .as_deref()
            .map(|i| status_maps(i, &project))
            .unwrap_or_default();
        self.project = project;
        self.stats_loaded = None;
        self.versions = None;
        self.error = None;
        self.touched = Touched::default();
        self.sync_due = true;
        // A read under way is of the previous checkout and will be dropped.
        self.pending |= self.in_flight;
        cx.emit(GitChanged {
            project: true,
            ..Default::default()
        });
        cx.notify();
        self.warm_choices(cx);
        self.watcher = None;
        self.unwatched = false;
        if self.active && self.available() {
            // Watch the new checkout instead; this reads it straight away.
            self.start_watching(cx);
        } else {
            self.reload(cx);
        }
    }
    /// While the window is active, read the status again whenever the
    /// checkout or its Git directory changes on disk. A checkout that cannot
    /// be watched is polled every 2s instead. The watch outlives the window
    /// losing focus: what changes meanwhile is read when it returns, and only
    /// then. Asked of no checkout ("~"), it waits for one.
    pub(crate) fn set_polling(&mut self, polling: bool, cx: &mut Context<Self>) {
        if polling == self.active {
            return;
        }
        self.active = polling;
        if !polling || !self.available() {
            return;
        }
        if self.watcher.is_none() {
            self.start_watching(cx);
            return;
        }
        if self.unwatched {
            self.start_timer(cx);
        }
        if self.touched.any() || self.stats_loaded.is_none() || self.unwatched {
            self.read_unless_reading(cx);
        }
    }
    /// A read under way already covers everything but what the watcher saw
    /// after it began.
    fn read_unless_reading(&mut self, cx: &mut Context<Self>) {
        if !self.in_flight || self.touched.any() {
            self.reload(cx);
        }
    }
    fn start_watching(&mut self, cx: &mut Context<Self>) {
        self.read_unless_reading(cx);
        let project = PathBuf::from(&self.project);
        let live = crate::outside::live(cx);
        self.watcher = Some(cx.spawn(async move |this, cx| {
            let watch = cx
                .background_executor()
                .spawn(async move {
                    let outside: Vec<_> = scm::git_dirs(&project)
                        .into_iter()
                        .filter(|dir| !dir.starts_with(&project))
                        .collect();
                    if live {
                        fs_watch::watch(&project, &outside).map(Some)
                    } else {
                        fs_watch::watchable(&project, &outside).then_some(None)
                    }
                })
                .await;
            let Some(watch) = watch else {
                let _ = this.update(cx, |this, cx| {
                    this.unwatched = true;
                    if this.active {
                        this.start_timer(cx);
                    }
                });
                return;
            };
            // Without live threads (the test executor, which no other thread
            // may wake), a watchable checkout counts as watched and reports
            // no change.
            let Some((watch, changes)) = watch else {
                return;
            };
            while changes.recv().await.is_ok() {
                cx.background_executor().timer(SETTLE).await;
                while changes.try_recv().is_ok() {}
                let touched = watch.take();
                if this.update(cx, |this, cx| this.saw(touched, cx)).is_err() {
                    return;
                }
            }
        }));
    }
    fn start_timer(&mut self, cx: &mut Context<Self>) {
        schedule::wake(self.poll, cx);
    }
    /// An unwatched checkout is read once its last read is an interval old;
    /// the scheduler runs this only while the app has focus.
    fn poll(&mut self, cx: &mut Context<Self>) -> Next {
        if !(self.active && self.unwatched && self.available()) {
            return Next::Idle;
        }
        let interval = poll_interval(&self.project);
        let now = cx.background_executor().now();
        if let Some(wait) = self
            .read_at
            .map(|at| (at + interval).saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
        {
            return Next::After(wait);
        }
        self.reload(cx);
        Next::After(interval)
    }
    /// The watcher reported changes: read them now, or when the window
    /// returns.
    fn saw(&mut self, touched: Touched, cx: &mut Context<Self>) {
        if touched.entries {
            monocode_core::files::invalidate_project_index(&self.project);
        }
        self.touched.merge(touched);
        if self.active {
            self.reload(cx);
        }
    }
    /// A watched checkout is read when the watcher saw something; one that
    /// cannot be watched is read again on focus once its snapshot is 30s old.
    pub(crate) fn resume(&mut self, cx: &mut Context<Self>) {
        let stale = if self.watched() {
            self.touched.any() || self.stats_loaded.is_none()
        } else {
            self.stats_loaded
                .is_none_or(|at| at.elapsed() >= RESUME_TTL)
        };
        if stale {
            self.read_unless_reading(cx);
        }
    }
    /// A mutation or file operation: reread now and tell every view what it
    /// touched. The views hear it with the read's result, once.
    pub(crate) fn changed(&mut self, touched: Touched, cx: &mut Context<Self>) {
        if touched.entries {
            monocode_core::files::invalidate_project_index(&self.project);
        }
        self.touched.merge(touched);
        self.reload(cx);
    }
    /// A session's turn ended. A watch that is being read reports what the
    /// turn did; otherwise (no watch, or a window out of focus that still
    /// shows the status) the turn's end is the signal to read.
    pub(crate) fn nudge(&mut self, cx: &mut Context<Self>) {
        if !self.watched() || !self.active {
            self.reload(cx);
        }
    }
    /// The checkout's branches and worktrees, read again after a ref moved
    /// and kept for the menus that open on them.
    fn warm_choices(&self, cx: &Context<Self>) {
        if !self.available() {
            return;
        }
        let project = self.project.clone();
        cx.background_executor()
            .spawn(async move {
                let _ = registry::load(std::path::Path::new(&project));
            })
            .detach();
    }
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.available() {
            return;
        }
        if self.in_flight {
            self.pending = true;
            return;
        }
        self.in_flight = true;
        self.read_at = Some(cx.background_executor().now());
        let carried = std::mem::take(&mut self.touched);
        let sync = self.wants_sync(carried);
        self.sync_due = false;
        let previous = self.index.clone();
        let project = self.project.clone();
        let path = PathBuf::from(&project);
        let work = cx.background_executor().spawn(async move {
            let index = scm::refresh_index(&path, previous.as_deref(), sync)?;
            let versions = scm::file_diff_versions(&path, &index).ok();
            Ok::<_, String>((index, versions))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.in_flight = false;
                // A slow or unavailable checkout keeps its last snapshot, and
                // never takes another checkout's.
                if this.project == project {
                    this.read(carried, sync, result, cx);
                }
                if std::mem::take(&mut this.pending) {
                    this.reload(cx);
                }
            });
        })
        .detach();
    }
    /// Whether a read also asks where HEAD stands against the upstream: only
    /// when a ref may have moved, which a checkout nobody watches cannot
    /// tell.
    fn wants_sync(&self, carried: Touched) -> bool {
        self.sync_due || carried.refs || !self.watched()
    }
    fn read(
        &mut self,
        carried: Touched,
        sync: bool,
        result: Result<(DiffIndex, Option<Versions>), String>,
        cx: &mut Context<Self>,
    ) {
        let (next, versions) = match result {
            Ok(read) => read,
            Err(error) => {
                // What the failed read was meant to report is still owed.
                self.touched.merge(carried);
                self.sync_due |= sync;
                if self.error.as_deref() != Some(error.as_str()) {
                    self.error = Some(error);
                    cx.notify();
                }
                return;
            }
        };
        let mut event = GitChanged::of(carried);
        let mut changed = self.error.take().is_some();
        self.stats_loaded = Some(Instant::now());
        let versions = versions.map(Arc::new);
        if self.index.as_deref() != Some(&next) || self.versions != versions {
            event.status = true;
            // With no watch to say that files appeared or vanished, a new
            // status is the only sign of it.
            event.entries |= !self.watched();
            if let Some(old) = &self.index
                && refs_moved(old, &next)
            {
                event.refs = true;
            }
            self.statuses = status_maps(&next, &self.project);
            self.index = Some(Arc::new(next));
            self.versions = versions;
            changed = true;
        }
        if event.status
            && let Some(index) = &self.index
        {
            registry::remember_index(&self.project, index.clone());
        }
        if event.refs {
            registry::invalidate(&self.project);
            self.warm_choices(cx);
        }
        if event.entries {
            monocode_core::files::invalidate_project_index(&self.project);
        }
        if event.any() {
            cx.emit(event);
        }
        if changed {
            cx.notify();
        }
    }
    pub(crate) fn has_changes(&self) -> bool {
        self.index.as_ref().is_some_and(|i| !i.files.is_empty())
    }
    #[cfg(test)]
    pub(crate) fn polling(&self) -> bool {
        self.active
    }
}

/// HEAD, a branch or the remote state differs between two reads.
fn refs_moved(old: &DiffIndex, new: &DiffIndex) -> bool {
    (
        &old.branch,
        &old.head,
        &old.upstream,
        &old.remote,
        &old.default_branch,
    ) != (
        &new.branch,
        &new.head,
        &new.upstream,
        &new.remote,
        &new.default_branch,
    ) || (old.ahead, old.behind, old.ahead_of_default, old.head_pushed)
        != (new.ahead, new.behind, new.ahead_of_default, new.head_pushed)
}

/// The checkout a project path names: `None` for no path and for "~", which
/// the shell passes when the active session has no project.
pub(crate) fn checkout(path: &str) -> Option<&str> {
    (!path.is_empty() && path != "~").then_some(path)
}
fn stats_of(index: &DiffIndex) -> DiffStats {
    DiffStats {
        files: index.files.len() as i64,
        additions: index.additions,
        deletions: index.deletions,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gpui::AppContext;
    use monocode_core::scm::ChangedFile;
    #[gpui::test]
    fn resuming_and_polling_together_read_the_status_once(cx: &mut gpui::TestAppContext) {
        let git = cx.new(|cx| ProjectGit::new("/work/app".into(), cx));
        git.update(cx, |git, cx| {
            assert!(git.in_flight, "opening a project reads it");
            git.resume(cx);
            git.set_polling(true, cx);
            assert!(
                !git.pending,
                "a read under way is not queued again by coming back to the window"
            );
        });
    }
    use std::{cell::RefCell, rc::Rc};

    /// A model that has finished its first read, with the events it emits.
    fn settled(
        project: &str,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<ProjectGit>, Rc<RefCell<Vec<GitChanged>>>) {
        let git = cx.new(|cx| ProjectGit::new(project.into(), cx));
        cx.run_until_parked();
        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        let subscription = cx.update(|cx| {
            cx.subscribe(&git, move |_, event: &GitChanged, _| {
                seen.borrow_mut().push(*event)
            })
        });
        std::mem::forget(subscription);
        (git, events)
    }
    fn read(
        git: &gpui::Entity<ProjectGit>,
        touched: Touched,
        index: DiffIndex,
        cx: &mut gpui::TestAppContext,
    ) {
        git.update(cx, |git, cx| {
            git.read(touched, false, Ok((index, None)), cx)
        });
    }
    fn on_branch(branch: &str, files: usize) -> DiffIndex {
        DiffIndex {
            branch: Some(branch.into()),
            ..(*index_with(files, 0, 0)).clone()
        }
    }

    /// Stands in for the watch a real window would have started.
    fn watch_stand_in(git: &gpui::Entity<ProjectGit>, cx: &mut gpui::TestAppContext) {
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}))
        });
    }

    #[gpui::test]
    fn without_a_watch_a_new_status_relists_folders(cx: &mut gpui::TestAppContext) {
        let (git, events) = settled("/work/polled", cx);
        read(&git, Touched::default(), on_branch("main", 1), cx);
        read(&git, Touched::default(), on_branch("main", 2), cx);
        assert_eq!(
            events.borrow().last().copied(),
            Some(GitChanged {
                status: true,
                entries: true,
                ..Default::default()
            }),
            "nothing else tells the Explorer that a file appeared"
        );
        watch_stand_in(&git, cx);
        read(&git, Touched::default(), on_branch("main", 3), cx);
        assert_eq!(
            events.borrow().last().copied(),
            Some(GitChanged {
                status: true,
                ..Default::default()
            }),
            "a watch reports new files itself"
        );
        git.update(cx, |git, _| git.unwatched = true);
        read(&git, Touched::default(), on_branch("main", 4), cx);
        assert!(
            events.borrow().last().is_some_and(|event| event.entries),
            "a watch that could not start reports nothing"
        );
    }

    #[gpui::test]
    fn a_failed_first_read_is_kept_until_one_works(cx: &mut gpui::TestAppContext) {
        let (git, events) = settled("/work/failing", cx);
        git.update(cx, |git, cx| {
            git.index = None;
            git.read(
                Touched::default(),
                false,
                Err("host unreachable".into()),
                cx,
            );
            assert_eq!(git.error(), Some("host unreachable"));
            assert!(git.index.is_none());
        });
        assert!(
            events.borrow().is_empty(),
            "a failure changes nothing to show"
        );
        read(&git, Touched::default(), on_branch("main", 1), cx);
        git.read_with(cx, |git, _| {
            assert_eq!(git.error(), None, "a read that works clears it");
            assert!(git.index.is_some());
        });
    }

    #[gpui::test]
    fn the_first_snapshot_is_announced_like_any_other(cx: &mut gpui::TestAppContext) {
        let (git, events) = settled("/work/first", cx);
        watch_stand_in(&git, cx);
        git.update(cx, |git, _| git.index = None);
        read(&git, Touched::default(), on_branch("main", 2), cx);
        assert_eq!(
            *events.borrow(),
            [GitChanged {
                status: true,
                ..Default::default()
            }],
            "views need no second subscription for the first load"
        );
    }

    #[gpui::test]
    fn an_event_says_what_changed(cx: &mut gpui::TestAppContext) {
        let (git, events) = settled("/work/payload", cx);
        watch_stand_in(&git, cx);
        read(&git, Touched::default(), on_branch("main", 2), cx);
        events.borrow_mut().clear();

        read(&git, Touched::default(), on_branch("main", 2), cx);
        assert!(events.borrow().is_empty(), "the same snapshot says nothing");

        read(&git, Touched::default(), on_branch("main", 3), cx);
        assert_eq!(
            events.borrow().last().copied(),
            Some(GitChanged {
                status: true,
                ..Default::default()
            }),
            "a changed file list is not a ref change"
        );

        read(&git, Touched::default(), on_branch("topic", 3), cx);
        assert_eq!(
            events.borrow().last().copied(),
            Some(GitChanged {
                refs: true,
                status: true,
                ..Default::default()
            }),
            "a branch change moves the refs"
        );

        events.borrow_mut().clear();
        let created = Touched {
            entries: true,
            ..Default::default()
        };
        read(&git, created, on_branch("topic", 3), cx);
        assert_eq!(
            *events.borrow(),
            [GitChanged {
                entries: true,
                ..Default::default()
            }],
            "a new file the status ignores still relists folders, once"
        );
    }

    #[gpui::test]
    fn the_last_snapshot_of_a_checkout_is_shared_not_copied(cx: &mut gpui::TestAppContext) {
        let (git, events) = settled("/work/shared-one", cx);
        read(&git, Touched::default(), on_branch("main", 4), cx);
        git.update(cx, |git, cx| git.set_project("/work/shared-two".into(), cx));
        assert_eq!(events.borrow().last().map(|e| e.project), Some(true));
        git.update(cx, |git, cx| git.set_project("/work/shared-one".into(), cx));
        git.read_with(cx, |git, _| {
            let shown = git.index.as_ref().expect("opens on its last snapshot");
            assert!(Arc::ptr_eq(
                shown,
                &registry::index("/work/shared-one").unwrap()
            ));
        });
    }

    #[gpui::test]
    fn without_live_threads_a_watched_checkout_wakes_nothing_from_another_thread(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("git-quiet-watch");
        let git = cx.new(|cx| ProjectGit::new(dir.to_string_lossy().into_owned(), cx));
        git.update(cx, |git, cx| git.set_polling(true, cx));
        cx.run_until_parked();
        git.read_with(cx, |git, _| {
            assert!(git.watched(), "a folder that exists counts as watched")
        });
        std::fs::write(dir.join("added.txt"), "added").unwrap();
        // Long enough for FSEvents to deliver the write; a watcher thread
        // waking the test executor fails the test when it ends.
        std::thread::sleep(Duration::from_millis(500));
        cx.run_until_parked();
        git.read_with(cx, |git, _| {
            assert!(!git.unwatched, "the checkout is not polled instead");
        });
    }

    #[gpui::test]
    fn a_watched_checkout_is_read_when_the_window_returns_only_if_something_changed(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("git-paused-watch");
        let (git, _) = settled(&dir.to_string_lossy(), cx);
        // Stands in for the watch a real window would have started.
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.set_polling(true, cx);
            assert!(!git.in_flight, "the first read is done: nothing to read");
        });
        git.update(cx, |git, cx| {
            git.set_polling(false, cx);
            assert!(git.watcher.is_some(), "losing focus keeps the watch");
            git.set_polling(true, cx);
            assert!(
                !git.in_flight,
                "nothing happened meanwhile: nothing to read"
            );
            git.set_polling(false, cx);
            git.saw(
                Touched {
                    content: true,
                    ..Default::default()
                },
                cx,
            );
            assert!(!git.in_flight, "a change while away is not read yet");
            git.resume(cx);
            assert!(git.in_flight, "the window coming back reads what changed");
        });
        cx.run_until_parked();
        git.update(cx, |git, cx| {
            assert!(!git.touched.any(), "the read took what was pending");
            git.set_polling(true, cx);
            assert!(!git.in_flight);
        });
    }

    #[gpui::test]
    fn a_turn_that_ends_rereads_only_a_checkout_nobody_watches(cx: &mut gpui::TestAppContext) {
        let (git, _) = settled("/work/nudged", cx);
        git.update(cx, |git, cx| {
            git.nudge(cx);
            assert!(git.in_flight, "with no watch the turn's end is the signal");
        });
        cx.run_until_parked();
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.active = true;
            git.nudge(cx);
            assert!(!git.in_flight, "a watch reports what the turn did");
            git.set_polling(false, cx);
            git.nudge(cx);
            assert!(
                git.in_flight,
                "out of focus the watch is not read, so the turn's end still is"
            );
        });
    }

    #[gpui::test]
    fn switching_checkout_during_a_read_reads_the_new_one(cx: &mut gpui::TestAppContext) {
        let (git, _) = settled("/work/before-switch", cx);
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.active = true;
            git.reload(cx);
            assert!(git.in_flight);
            git.set_project("/work/after-switch".into(), cx);
        });
        // The read under way returns for the old checkout and is dropped, so
        // another must follow for the new one.
        cx.run_until_parked();
        git.read_with(cx, |git, _| {
            assert_eq!(git.project(), "/work/after-switch");
            assert!(!git.pending);
            assert!(
                git.stats_loaded.is_some() || git.error().is_some(),
                "the new checkout was read"
            );
        });
    }

    #[gpui::test]
    fn what_the_watcher_saw_during_a_read_is_read_after_it(cx: &mut gpui::TestAppContext) {
        let (git, _) = settled("/work/seen-meanwhile", cx);
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.reload(cx);
            git.saw(
                Touched {
                    content: true,
                    ..Default::default()
                },
                cx,
            );
            git.set_polling(true, cx);
            assert!(git.pending, "the read under way began before the change");
        });
    }

    #[gpui::test]
    fn a_hidden_surface_lets_its_watch_go(cx: &mut gpui::TestAppContext) {
        let (git, _) = settled("/work/hidden", cx);
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.active = true;
            git.stop_watching();
            assert!(git.watcher.is_none() && !git.active);
            git.set_polling(true, cx);
            assert!(git.watcher.is_some(), "showing it again watches anew");
            assert!(git.in_flight, "and reads what it missed");
        });
    }

    #[gpui::test]
    fn a_settle_reads_the_upstream_again_only_after_a_ref_moved(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-git-settle-{}",
            monocode_core::util::ids::new_id()
        ));
        let (repo, origin) = (dir.join("repo"), dir.join("origin"));
        std::fs::create_dir_all(&repo).unwrap();
        let run = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&dir, &["init", "--bare", "origin"]);
        run(&repo, &["init"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-m", "base"]);
        run(
            &repo,
            &["remote", "add", "origin", &origin.to_string_lossy()],
        );
        run(&repo, &["push", "-u", "origin", "main"]);
        let upstream = |git: &gpui::Entity<ProjectGit>, cx: &mut gpui::TestAppContext| {
            git.read_with(cx, |git, _| git.index.as_ref().unwrap().upstream.clone())
        };
        let (git, _) = settled(&repo.to_string_lossy(), cx);
        watch_stand_in(&git, cx);
        assert_eq!(upstream(&git, cx).as_deref(), Some("origin/main"));

        run(&repo, &["branch", "--unset-upstream"]);
        std::fs::write(repo.join("a.txt"), "edited\n").unwrap();
        let edit = Touched {
            content: true,
            ..Default::default()
        };
        git.update(cx, |git, cx| git.changed(edit, cx));
        cx.run_until_parked();
        git.read_with(cx, |git, _| assert!(git.has_changes()));
        assert_eq!(
            upstream(&git, cx).as_deref(),
            Some("origin/main"),
            "a worktree edit reads no upstream"
        );

        let moved = Touched {
            refs: true,
            ..Default::default()
        };
        git.update(cx, |git, cx| git.changed(moved, cx));
        cx.run_until_parked();
        assert_eq!(upstream(&git, cx), None, "a ref change reads it again");

        run(&repo, &["branch", "--set-upstream-to=origin/main"]);
        git.update(cx, |git, cx| {
            git.unwatched = true;
            git.changed(edit, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            upstream(&git, cx).as_deref(),
            Some("origin/main"),
            "without a watch nothing says a ref moved, so every read asks"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_failed_read_keeps_the_pending_upstream_sync(cx: &mut gpui::TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("git-failed-sync");
        let (repo, origin) = (dir.join("repo"), dir.join("origin"));
        std::fs::create_dir_all(&repo).unwrap();
        let run = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&dir, &["init", "--bare", "origin"]);
        run(&repo, &["init"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-m", "base"]);
        run(
            &repo,
            &["remote", "add", "origin", &origin.to_string_lossy()],
        );
        run(&repo, &["push", "-u", "origin", "main"]);

        let upstream = |git: &gpui::Entity<ProjectGit>, cx: &mut gpui::TestAppContext| {
            git.read_with(cx, |git, _| git.index.as_ref().unwrap().upstream.clone())
        };
        let (git, _) = settled(&repo.to_string_lossy(), cx);
        watch_stand_in(&git, cx);
        assert_eq!(upstream(&git, cx).as_deref(), Some("origin/main"));

        // Upstream changes while a sync-owing read fails; the next watched
        // content settle must still re-read upstream instead of reusing the
        // remembered snapshot.
        run(&repo, &["branch", "--unset-upstream"]);
        git.update(cx, |git, cx| {
            git.sync_due = true;
            let carried = std::mem::take(&mut git.touched);
            let sync = git.wants_sync(carried);
            git.sync_due = false;
            assert!(sync);
            git.read(carried, sync, Err("transient git error".into()), cx);
            assert!(git.wants_sync(Touched::default()));
        });

        std::fs::write(repo.join("a.txt"), "edited\n").unwrap();
        git.update(cx, |git, cx| {
            git.changed(
                Touched {
                    content: true,
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            upstream(&git, cx),
            None,
            "the owed upstream sync runs on the next watched read"
        );
    }

    struct Window {
        _watch: Vec<gpui::Subscription>,
    }
    impl gpui::Render for Window {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::div()
        }
    }

    #[gpui::test]
    fn an_unwatched_checkout_is_polled_only_while_the_app_has_focus(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|window, cx| Window {
            _watch: schedule::follow_window(window, cx).into(),
        });
        cx.update(|window, _| window.activate_window());
        let git = cx.new(|cx| ProjectGit::new("/work/unwatched".into(), cx));
        git.update(cx, |git, cx| {
            git.watcher = Some(cx.spawn(async move |_, _| {}));
            git.unwatched = true;
            git.set_polling(true, cx);
        });
        cx.run_until_parked();
        let read_at = |cx: &mut gpui::VisualTestContext| git.read_with(cx, |git, _| git.read_at);
        let first = read_at(cx);
        cx.executor().advance_clock(POLL);
        cx.run_until_parked();
        let polled = read_at(cx);
        assert!(polled > first, "an interval later it reads again");

        cx.deactivate_window();
        cx.executor().advance_clock(POLL * 10);
        cx.run_until_parked();
        assert_eq!(read_at(cx), polled, "out of focus nothing polls");

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(read_at(cx) > polled, "focus coming back reads at once");

        git.update(cx, |git, _| git.stop_watching());
        let stopped = read_at(cx);
        cx.executor().advance_clock(POLL * 10);
        cx.run_until_parked();
        assert_eq!(read_at(cx), stopped, "nothing shows it: nothing polls");
    }

    #[test]
    fn a_remote_checkout_is_polled_less_often_than_a_local_one() {
        assert_eq!(poll_interval("/work/app"), POLL);
        assert!(poll_interval("remote://box/home/me/app") > POLL * 2);
    }
    /// A status snapshot with `files` changed files and these line totals.
    pub(crate) fn index_with(files: usize, additions: i64, deletions: i64) -> Arc<DiffIndex> {
        Arc::new(DiffIndex {
            files: (0..files)
                .map(|ix| file(&format!("/r/{ix}.rs"), "modified"))
                .collect(),
            additions,
            deletions,
            ..Default::default()
        })
    }
    fn file(path: &str, status: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            relative: path.trim_start_matches("/r/").into(),
            status: status.into(),
            additions: 0,
            deletions: 0,
            staged: false,
            unstaged: true,
        }
    }
    #[test]
    fn folders_take_their_most_significant_status() {
        let index = DiffIndex {
            files: vec![
                file("/r/a/b/new.rs", "untracked"),
                file("/r/a/b/old.rs", "modified"),
                file("/r/a/gone.rs", "deleted"),
            ],
            ..Default::default()
        };
        let map = status_maps(&index, "/r");
        assert_eq!(map.dirs["/r/a/b"], FileStatus::Modified);
        assert_eq!(map.dirs["/r/a"], FileStatus::Modified);
        assert!(!map.dirs.contains_key("/r"));
        assert_eq!(map.files["/r/a/gone.rs"], FileStatus::Deleted);
    }

    #[gpui::test]
    fn watcher_entries_event_invalidates_shared_project_index(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-git-watch-index-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("initial.rs"), "").unwrap();
        let project = dir.to_string_lossy().into_owned();
        let (git, _) = settled(&project, cx);
        watch_stand_in(&git, cx);
        let first = monocode_core::files::project_index(&project, None).unwrap();
        assert!(monocode_core::files::is_index_current(&project, &first));
        git.update(cx, |git, cx| {
            git.saw(
                Touched {
                    content: true,
                    ..Default::default()
                },
                cx,
            );
            assert!(monocode_core::files::is_index_current(&project, &first));
            git.saw(
                Touched {
                    entries: true,
                    ..Default::default()
                },
                cx,
            );
            assert!(!monocode_core::files::is_index_current(&project, &first));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
