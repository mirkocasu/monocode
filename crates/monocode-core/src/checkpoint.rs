//! Git-backed recordings of workspace changes during a turn. These snapshots
//! record what changed.
//! A turn's baseline keeps the previous turn's pending files as they were
//! before it, so the latest recording covers the session's outstanding work.
//! Shared reviews require successful edit evidence for each displayed file,
//! without inferring which process owns individual lines. Synchronous: callers
//! run these on a background executor.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::util::git::Git;
use crate::util::limits::MAX_TEXT_FILE_BYTES;
use crate::util::{env::expand_home, paths::path_to_js};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFile {
    pub path: String,
    pub relative: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
    /// True when an exact recorded before/after diff is available.
    pub exact: bool,
    /// False when restoring could overwrite a change made outside this session.
    pub undoable: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointStatus {
    pub files: Vec<CheckpointFile>,
}

enum FileState {
    Contents(Vec<u8>),
    Missing,
    Skipped,
}

/// Turns whose snapshot refs are kept in the repository; older ones are
/// pruned when a turn finishes.
const KEPT_TURNS: usize = 3;

/// Per-session recordings under the app's data directory. Every operation
/// takes its checkout's lock itself, so sessions in other repositories never
/// wait for it.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    gates: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    reviews: Arc<Mutex<HashMap<PathBuf, ReviewSummary>>>,
}

/// What `active_turns` needs of a session's `turn-review.json`, kept while the
/// file is unchanged so that scanning every session does not parse them all.
#[derive(Clone)]
struct ReviewSummary {
    modified: SystemTime,
    len: u64,
    cwd: String,
    owner: Option<TurnOwner>,
}

static STORE: OnceLock<Store> = OnceLock::new();

/// Install the app's store once, at `data_dir/checkpoints`.
pub fn init(root: PathBuf) {
    let _ = STORE.set(Store::new(root));
}

pub fn store() -> Option<&'static Store> {
    STORE.get()
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            gates: Default::default(),
            reviews: Default::default(),
        }
    }

    /// Runs `operation` while holding the lock of the outermost repository
    /// `cwd` is in (the folder itself without one). Sessions sharing a
    /// checkout, including nested folders of it, take turns; others never
    /// wait.
    fn exclusive<T>(
        &self,
        cwd: &str,
        operation: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let root = expand_home(Path::new(cwd.trim()));
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        // A turn marks every running turn in a folder nested with its own as
        // shared, rewriting their reviews; a submodule or nested repository
        // must therefore wait for the repository around it.
        let key = root
            .ancestors()
            .filter(|dir| dir.join(".git").exists())
            .last()
            .unwrap_or(&root)
            .to_path_buf();
        let gate = self
            .gates
            .lock()
            .map_err(|_| "Checkpoint store lock poisoned".to_string())?
            .entry(key)
            .or_default()
            .clone();
        let _guard = gate
            .lock()
            .map_err(|_| "Checkpoint store lock poisoned".to_string())?;
        operation()
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id)
    }

    /// Successful structured edits by this session's running turn.
    pub fn capture(&self, session_id: &str, cwd: &str, paths: &[String]) -> Result<(), String> {
        validate_id(session_id, "session")?;
        if paths.is_empty() {
            return Ok(());
        }
        self.exclusive(cwd, || self.capture_turn_paths(session_id, cwd, paths))
            .map(|_| ())
    }

    pub fn status(&self, session_id: &str, cwd: &str) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        self.exclusive(cwd, || self.turn_status(session_id, cwd))
            .map(Option::unwrap_or_default)
    }

    /// A presentation-only read, without persisting newly resolved paths.
    /// The caller holds the checkout's lock.
    fn status_readonly(&self, session_id: &str, cwd: &str) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        Ok(self
            .turn_status_inner(session_id, cwd, false)?
            .unwrap_or_default())
    }

    /// Native UI handles and desktop UUIDs can name the same conversation.
    /// Read its newest recording in place, without migrating either directory.
    pub fn status_readonly_aliases(
        &self,
        session_ids: &[String],
        cwd: &str,
    ) -> Result<CheckpointStatus, String> {
        for id in session_ids {
            validate_id(id, "session")?;
        }
        let latest = session_ids
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let modified = std::fs::metadata(self.session_dir(id).join("turn-review.json"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((modified, std::cmp::Reverse(index), id))
            })
            .max_by_key(|(modified, index, _)| (*modified, *index));
        latest.map_or_else(
            || Ok(CheckpointStatus::default()),
            |(_, _, id)| self.exclusive(cwd, || self.status_readonly(id, cwd)),
        )
    }

    pub fn file_diff(
        &self,
        session_id: &str,
        cwd: &str,
        relative: &str,
    ) -> Result<crate::scm::FileDiff, String> {
        validate_id(session_id, "session")?;
        self.exclusive(cwd, || self.turn_file_diff(session_id, cwd, relative))?
            .ok_or_else(|| "Session changes are no longer available".into())
    }

    pub fn undo(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        Ok(self
            .exclusive(cwd, || self.undo_turn(session_id, cwd, relative))?
            .unwrap_or_default())
    }

    pub fn keep(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        Ok(self
            .exclusive(cwd, || self.keep_turn(session_id, cwd, relative))?
            .unwrap_or_default())
    }

    pub fn forget(&self, session_id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        self.forget_turns(session_id)?;
        let dir = self.session_dir(session_id);
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Forgets the recordings of sessions that no longer exist, which a failed
    /// `forget` leaves behind. `live` runs after the folders are listed, so a
    /// session created while listing is never mistaken for an orphan. Negative
    /// names are remote handles, which `live` cannot see; they are kept.
    /// Returns how many were forgotten.
    pub fn sweep(&self, live: impl FnOnce() -> Result<HashSet<String>, String>) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        let names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('-') && validate_id(name, "session").is_ok())
            .collect();
        if names.is_empty() {
            return 0;
        }
        let live = match live() {
            Ok(live) => live,
            Err(error) => {
                eprintln!("Cannot tell which checkpoints are orphaned: {error}");
                return 0;
            }
        };
        let mut forgotten = 0;
        for name in names.iter().filter(|name| !live.contains(*name)) {
            match self.forget(name) {
                Ok(()) => forgotten += 1,
                Err(error) => {
                    eprintln!("Could not forget the checkpoints of session {name}: {error}")
                }
            }
        }
        forgotten
    }

    pub fn begin_turn(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        validate_id(id, "turn")?;
        self.exclusive(cwd, || self.begin_turn_locked(session_id, cwd, id))
    }

    fn begin_turn_locked(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        let root = std::fs::canonicalize(project_root(cwd)?).map_err(|e| e.to_string())?;
        let discovered = git_command(&root, &["rev-parse", "--show-toplevel"])
            .c_locale()
            .checked();
        if let Err(error) = &discovered {
            if error.contains("not a git repository")
                && read_review(&self.session_dir(session_id))?.is_none()
            {
                // Folders without Git have no recorded review.
                return Ok(());
            }
        }
        let dir = self.session_dir(session_id);
        let mut review = read_review(&dir)?
            .filter(|saved| saved.cwd == path_to_js(&root))
            .unwrap_or(TurnReview {
                cwd: path_to_js(&root),
                repo: String::new(),
                active: None,
                latest: None,
            });
        let pending = review
            .active
            .clone()
            .filter(|turn| turn.before.is_some() && turn.error.is_none());
        if let Some(pending) = &pending {
            // A reload can interrupt checkpoint completion after the provider
            // already wrote files. Continue from that original boundary.
            self.finish_turn_locked(session_id, cwd, &pending.id)?;
            review = read_review(&dir)?.ok_or("Missing continued turn review")?;
        }
        // Work the previous turn left pending keeps its original contents in
        // this turn's baseline, so the review covers the session until it is
        // kept, undone or committed. Every other file starts fresh.
        let carried = if pending.is_none() {
            self.pending_baseline(session_id, cwd, &review)
        } else {
            Carried::default()
        };
        let mut turn = RecordedTurn {
            id: id.into(),
            before: pending.as_ref().and_then(|turn| turn.before.clone()),
            after: None,
            head: if let Some(pending) = &pending {
                pending.head.clone()
            } else {
                run_git(&root, &["rev-parse", "--verify", "HEAD"])
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
            },
            shared: pending.as_ref().is_some_and(|turn| turn.shared) || carried.shared,
            owner: Some(TurnOwner::current()),
            error: None,
            dismissed: BTreeSet::new(),
            edited: pending
                .as_ref()
                .map(|turn| turn.edited.clone())
                .unwrap_or_else(|| carried.edited.clone()),
        };
        // Publish the pending state first. A failed baseline must not leave the
        // previous turn's card underneath the new response.
        review.active = Some(turn.clone());
        write_review(&dir, &review)?;
        let capture = (|| {
            review.repo = String::from_utf8(discovered?)
                .map_err(|e| e.to_string())?
                .trim_end_matches(['\r', '\n'])
                .to_string();
            // Shared checkouts can include another session's writes. Keep the
            // recorded diff exact, but never offer to restore those turns.
            for other_dir in self.active_turns(&root, session_id)? {
                let Some(mut other) = read_review(&other_dir)? else {
                    continue;
                };
                turn.shared = true;
                if let Some(active) = other.active.as_mut() {
                    active.shared = true;
                }
                write_review(&other_dir, &other)?;
            }
            let reference = turn_ref(session_id, id, "before");
            if let Some(before) = &turn.before {
                run_git(&root, &["update-ref", &reference, before])?;
                Ok(before.clone())
            } else {
                let fresh = capture_workspace(&root, &reference)?;
                if carried.files.is_empty() {
                    Ok(fresh)
                } else {
                    overlay_baseline(&root, &fresh, &carried.files, &reference)
                }
            }
        })();
        match capture {
            Ok(oid) => turn.before = Some(oid),
            Err(error) => turn.error = Some(error),
        }
        review.active = Some(turn.clone());
        write_review(&dir, &review)?;
        match turn.error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn finish_turn(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        validate_id(id, "turn")?;
        self.exclusive(cwd, || self.finish_turn_locked(session_id, cwd, id))
    }

    fn finish_turn_locked(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        let dir = self.session_dir(session_id);
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(());
        };
        let Some(mut turn) = review.active.take().filter(|turn| turn.id == id) else {
            return Ok(());
        };
        if turn.before.is_some() {
            match capture_workspace(Path::new(&review.cwd), &turn_ref(session_id, id, "after")) {
                Ok(oid) => turn.after = Some(oid),
                Err(error) => turn.error = Some(error),
            }
        }
        let error = turn.error.clone();
        write_json(
            &dir.join("turns").join(format!("{id}.json")),
            &SavedTurn {
                cwd: review.cwd.clone(),
                repo: review.repo.clone(),
                turn: turn.clone(),
            },
        )?;
        review.latest = Some(turn);
        write_review(&dir, &review)?;
        // A failed prune only leaves refs for the next turn to retry.
        let _ = prune_turn_refs(Path::new(&review.cwd), session_id, id);
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The previous turn's still-pending files with their contents before it,
    /// as its review shows them: not kept, undone or committed.
    fn pending_baseline(&self, session_id: &str, cwd: &str, review: &TurnReview) -> Carried {
        let Some(previous) = review.latest.as_ref().filter(|_| review.active.is_none()) else {
            return Carried::default();
        };
        let Ok(Some(status)) = self.turn_status_inner(session_id, cwd, false) else {
            return Carried::default();
        };
        let pending: HashSet<_> = status.files.iter().map(|f| f.relative.as_str()).collect();
        let Ok(recorded) = changes(Path::new(&review.cwd), previous) else {
            return Carried::default();
        };
        let files: Vec<_> = recorded
            .into_iter()
            .filter(|change| pending.contains(change.relative.as_str()))
            .map(|change| (change.relative, change.before))
            .collect();
        Carried {
            shared: previous.shared && !files.is_empty(),
            edited: previous
                .edited
                .iter()
                .filter(|path| pending.contains(path.as_str()))
                .cloned()
                .collect(),
            files,
        }
    }

    fn capture_turn_paths(
        &self,
        session_id: &str,
        cwd: &str,
        paths: &[String],
    ) -> Result<bool, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(false);
        };
        let Some(active) = review.active.as_mut() else {
            // Late tool events must not change the last completed turn.
            return Ok(true);
        };
        let workspace = project_root(cwd)?;
        let mut dirty = false;
        for path in paths {
            if let Ok(relative) = resolve_edit_path(&workspace, Path::new(&review.cwd), path) {
                dirty |= active.edited.insert(relative);
            }
        }
        if dirty {
            write_review(&self.session_dir(session_id), &review)?;
        }
        Ok(true)
    }

    fn matching_turn_review(
        &self,
        session_id: &str,
        cwd: &str,
    ) -> Result<Option<TurnReview>, String> {
        let Some(review) = read_review(&self.session_dir(session_id))? else {
            return Ok(None);
        };
        let root = std::fs::canonicalize(project_root(cwd)?).map_err(|e| e.to_string())?;
        Ok((review.cwd == path_to_js(&root)).then_some(review))
    }

    /// The review folders of other sessions with a running turn in `root`'s
    /// checkout, nested folders included.
    fn active_turns(&self, root: &Path, except: &str) -> Result<Vec<PathBuf>, String> {
        let root = review_comparison_path(root);
        let mut active = Vec::new();
        if !self.root.exists() {
            return Ok(active);
        }
        for entry in std::fs::read_dir(&self.root).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_name() == except {
                continue;
            }
            let Some(review) = self.review_summary(&entry.path())? else {
                continue;
            };
            let other = review_comparison_path(Path::new(&review.cwd));
            // A turn whose process exited never finishes; it must not
            // mark this checkout's later turns as shared.
            let running = review.owner.as_ref().is_some_and(TurnOwner::running);
            if running && (root.starts_with(&other) || other.starts_with(&root)) {
                active.push(entry.path());
            }
        }
        Ok(active)
    }

    /// The session's active turn, if any, parsed only when its file changed.
    fn review_summary(&self, dir: &Path) -> Result<Option<ReviewSummary>, String> {
        let path = dir.join("turn-review.json");
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let stamp = meta.modified().ok().map(|modified| (modified, meta.len()));
        // A write within the clock's granularity of the last one can keep the
        // same stamp, so recent files are always read.
        let settled = stamp.filter(|(modified, _)| {
            modified
                .elapsed()
                .is_ok_and(|age| age > std::time::Duration::from_secs(2))
        });
        if let Some((modified, len)) = settled {
            let reviews = self
                .reviews
                .lock()
                .map_err(|_| "Checkpoint store lock poisoned".to_string())?;
            if let Some(known) = reviews
                .get(&path)
                .filter(|known| known.modified == modified && known.len == len)
            {
                return Ok(known.owner.is_some().then(|| known.clone()));
            }
        }
        let Some(review) = read_review(dir)? else {
            return Ok(None);
        };
        let summary = ReviewSummary {
            modified: stamp.map_or(SystemTime::UNIX_EPOCH, |(modified, _)| modified),
            len: meta.len(),
            cwd: review.cwd,
            owner: review.active.and_then(|turn| turn.owner),
        };
        if settled.is_some() {
            self.reviews
                .lock()
                .map_err(|_| "Checkpoint store lock poisoned".to_string())?
                .insert(path, summary.clone());
        }
        Ok(summary.owner.is_some().then_some(summary))
    }

    fn turn_status(&self, session_id: &str, cwd: &str) -> Result<Option<CheckpointStatus>, String> {
        self.turn_status_inner(session_id, cwd, true)
    }

    fn turn_status_inner(
        &self,
        session_id: &str,
        cwd: &str,
        persist_resolved: bool,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let turn = completed_turn(&review)?;
        let root = PathBuf::from(&review.cwd);
        let head = run_git(&root, &["rev-parse", "--verify", "HEAD"])
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string());
        let recorded = changes(&root, turn)?;
        let mut resolved = resolved_turn_paths(&root, turn, &recorded, head.as_deref())?;
        let hashes = Hashes::of(
            &root,
            recorded.iter().filter(|change| {
                !turn.dismissed.contains(&change.relative) && !resolved.contains(&change.relative)
            }),
        );
        // Discarded outside the app, as from the changes panel: the file is
        // back to its contents before the session, so nothing is pending.
        resolved.extend(
            recorded
                .iter()
                .filter(|change| {
                    !turn.dismissed.contains(&change.relative)
                        && !resolved.contains(&change.relative)
                        && reverted(&root, change, &hashes)
                })
                .map(|change| change.relative.clone())
                .collect::<Vec<_>>(),
        );
        if !resolved.is_empty() {
            // Dismiss accepted work durably so later edits cannot resurrect
            // this turn's card. Its saved snapshots remain available to review.
            review.latest.as_mut().unwrap().dismissed.extend(resolved);
            if persist_resolved {
                write_review(&self.session_dir(session_id), &review)?;
            }
        }
        let turn = completed_turn(&review)?;
        let can_restore =
            !turn.shared && head == turn.head && self.active_turns(&root, session_id)?.is_empty();
        let files = recorded
            .into_iter()
            .filter(|change| !turn.dismissed.contains(&change.relative))
            .filter(|change| !turn.shared || turn.edited.contains(&change.relative))
            .map(|change| {
                let undoable = can_restore && restorable(&root, &change, &hashes);
                CheckpointFile {
                    path: path_to_js(&root.join(&change.relative)),
                    relative: change.relative,
                    status: change.status,
                    additions: change.additions,
                    deletions: change.deletions,
                    exact: true,
                    undoable,
                }
            })
            .collect();
        Ok(Some(CheckpointStatus { files }))
    }

    fn turn_file_diff(
        &self,
        session_id: &str,
        cwd: &str,
        relative: &str,
    ) -> Result<Option<crate::scm::FileDiff>, String> {
        let Some(review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let turn = completed_turn(&review)?;
        let root = Path::new(&review.cwd);
        let relative = resolve_turn_path(relative)?;
        let change = changes(root, turn)?
            .into_iter()
            .find(|change| change.relative == relative)
            .ok_or("This file did not change during the recorded turn")?;
        let original = read_blob(root, change.before.as_ref())?;
        let current = read_blob(root, change.after.as_ref())?;
        let too_large =
            matches!(original, FileState::Skipped) || matches!(current, FileState::Skipped);
        let binary = state_is_binary(&original) || state_is_binary(&current);
        let (original, current) = if too_large || binary {
            (String::new(), String::new())
        } else {
            (state_text(original), state_text(current))
        };
        Ok(Some(crate::scm::FileDiff {
            path: path_to_js(&root.join(&relative)),
            relative,
            status: change.status,
            original: original.into(),
            current: current.into(),
            binary,
            too_large,
        }))
    }

    fn keep_turn(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let recorded = completed_turn(&review)?;
        let root = Path::new(&review.cwd);
        let dismissed = match relative {
            Some(relative) => vec![resolve_turn_path(relative)?],
            None => changes(root, recorded)?
                .into_iter()
                .map(|change| change.relative)
                .collect(),
        };
        review.latest.as_mut().unwrap().dismissed.extend(dismissed);
        write_review(&self.session_dir(session_id), &review)?;
        self.turn_status(session_id, cwd)
    }

    fn undo_turn(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let status = self.turn_status(session_id, cwd)?.unwrap();
        let root = Path::new(&review.cwd);
        let relative = relative.map(resolve_turn_path).transpose()?;
        let selected: Vec<_> = status
            .files
            .iter()
            .filter(|file| {
                relative
                    .as_ref()
                    .is_none_or(|relative| *relative == file.relative)
            })
            .collect();
        if selected.iter().any(|file| !file.undoable) {
            return Err("Cannot safely undo this turn: the workspace was shared, the branch moved, or a recorded file changed afterward".into());
        }
        let turn = completed_turn(&review)?;
        let selected: HashSet<_> = selected.iter().map(|file| file.relative.as_str()).collect();
        let changes: Vec<_> = changes(root, turn)?
            .into_iter()
            .filter(|change| selected.contains(change.relative.as_str()))
            .collect();
        // Validate all paths again before restoring any, preserving later edits
        // and refusing symlink traversal. The user's Git index is never reset.
        let hashes = Hashes::of(root, changes.iter());
        if changes
            .iter()
            .any(|change| !restorable(root, change, &hashes))
        {
            return Err("Cannot safely undo: a recorded file changed after the checkpoint".into());
        }
        for change in changes {
            if change.before.is_some() {
                run_git(
                    root,
                    &[
                        "restore",
                        "--source",
                        turn.before.as_deref().unwrap(),
                        "--worktree",
                        "--",
                        &change.relative,
                    ],
                )?;
            } else {
                std::fs::remove_file(root.join(&change.relative)).map_err(|e| e.to_string())?;
            }
        }
        self.keep_turn(session_id, cwd, relative.as_deref())
    }

    fn forget_turns(&self, session_id: &str) -> Result<(), String> {
        let dir = self.session_dir(session_id);
        let mut repos = BTreeSet::new();
        if let Some(review) = read_review(&dir)? {
            repos.insert(review.repo);
        }
        let history = dir.join("turns");
        if history.exists() {
            for entry in std::fs::read_dir(history).map_err(|e| e.to_string())? {
                let saved: SavedTurn = serde_json::from_slice(
                    &std::fs::read(entry.map_err(|e| e.to_string())?.path())
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                repos.insert(saved.repo);
            }
        }
        let prefix = format!("refs/monocode/checkpoints/{session_id}/");
        // One repository failing leaves the recordings in place for a retry
        // and must not keep the others' refs from going.
        let mut failed = None;
        for repo in repos {
            if !Path::new(&repo).is_dir() {
                continue;
            }
            let deleted = self.exclusive(&repo, || {
                let refs = run_git(
                    Path::new(&repo),
                    &["for-each-ref", "--format=%(refname)", &prefix],
                )?;
                for reference in String::from_utf8_lossy(&refs)
                    .lines()
                    .filter(|reference| reference.starts_with(&prefix))
                {
                    run_git(Path::new(&repo), &["update-ref", "-d", reference])?;
                }
                Ok(())
            });
            if let Err(error) = deleted {
                failed.get_or_insert(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

/// Deletes the snapshot refs of this session's turns older than the newest
/// `KEPT_TURNS`, so the repository's refs and objects stop growing with every
/// turn. The turn that just finished is always kept.
fn prune_turn_refs(root: &Path, session: &str, finished: &str) -> Result<(), String> {
    let prefix = format!("refs/monocode/checkpoints/{session}/");
    let listing = run_git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(committerdate:unix)",
            &prefix,
        ],
    )?;
    let mut turns: BTreeMap<String, (i64, Vec<String>)> = BTreeMap::new();
    for line in String::from_utf8_lossy(&listing).lines() {
        let Some((reference, date)) = line.rsplit_once(' ') else {
            continue;
        };
        let Some(turn) = reference
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split('/').next())
        else {
            continue;
        };
        let entry = turns.entry(turn.to_owned()).or_default();
        entry.0 = entry.0.max(date.parse().unwrap_or(0));
        entry.1.push(reference.to_owned());
    }
    let mut ordered: Vec<_> = turns
        .into_iter()
        .filter(|(turn, _)| turn != finished)
        .collect();
    ordered.sort_by_key(|(_, (date, _))| std::cmp::Reverse(*date));
    for (_, (_, references)) in ordered.into_iter().skip(KEPT_TURNS - 1) {
        for reference in references {
            run_git(root, &["update-ref", "-d", &reference])?;
        }
    }
    Ok(())
}

fn review_comparison_path(path: &Path) -> PathBuf {
    // path_to_js replaces Windows separators, including in canonical verbatim
    // paths. Restore native separators before comparing path components.
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

fn completed_turn(review: &TurnReview) -> Result<&RecordedTurn, String> {
    let turn = review
        .active
        .as_ref()
        .or(review.latest.as_ref())
        .ok_or("No recorded turn is available")?;
    if let Some(error) = &turn.error {
        return Err(format!("Could not record workspace changes: {error}"));
    }
    if review.active.is_some() {
        return Err("The turn ended without a final workspace checkpoint".into());
    }
    if turn.before.is_none() || turn.after.is_none() {
        return Err("The turn's workspace checkpoints are incomplete".into());
    }
    Ok(turn)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedTurn {
    id: String,
    before: Option<String>,
    after: Option<String>,
    head: Option<String>,
    shared: bool,
    /// The process recording the active turn. Older recordings have none and
    /// count as abandoned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<TurnOwner>,
    error: Option<String>,
    #[serde(default)]
    dismissed: BTreeSet<String>,
    /// Files reported by this session's successful structured edit tools.
    /// Older shared snapshots have no attribution evidence and stay out of the card.
    #[serde(default)]
    edited: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TurnOwner {
    pid: u32,
    /// Tells this launch apart from an earlier process that had the same pid.
    launch: String,
    /// The process's start, where the system can tell it: another process
    /// given the same pid later has a different one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started: Option<String>,
}

impl TurnOwner {
    fn current() -> Self {
        let pid = std::process::id();
        Self {
            pid,
            launch: launch_id().to_owned(),
            started: crate::resources::identity(pid),
        }
    }

    fn running(&self) -> bool {
        if self.pid == std::process::id() {
            return self.launch == launch_id();
        }
        match &self.started {
            Some(started) => crate::resources::identity(self.pid).as_ref() == Some(started),
            None => process_running(self.pid),
        }
    }
}

fn launch_id() -> &'static str {
    static LAUNCH: OnceLock<String> = OnceLock::new();
    LAUNCH.get_or_init(new_turn_id)
}

#[cfg(unix)]
fn process_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Without a cheap check, another process's turn stays shared.
#[cfg(not(unix))]
fn process_running(_pid: u32) -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct TurnReview {
    cwd: String,
    repo: String,
    active: Option<RecordedTurn>,
    latest: Option<RecordedTurn>,
}

#[derive(Serialize, Deserialize)]
struct SavedTurn {
    cwd: String,
    repo: String,
    turn: RecordedTurn,
}

#[derive(Clone, PartialEq, Eq)]
struct Blob {
    mode: String,
    oid: String,
}

struct Change {
    relative: String,
    before: Option<Blob>,
    after: Option<Blob>,
    status: String,
    additions: i64,
    deletions: i64,
}

fn turn_ref(session: &str, turn: &str, side: &str) -> String {
    format!("refs/monocode/checkpoints/{session}/{turn}/{side}")
}

// Git's NUL-delimited output already contains literal paths. Never trim them
// or interpret rename notation: those characters can be part of a filename.
fn resolve_turn_path(relative: &str) -> Result<String, String> {
    if relative.is_empty()
        || relative.contains('\0')
        || Path::new(relative).is_absolute()
        || Path::new(relative)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || relative
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".." | ".git"))
    {
        return Err("Invalid checkpoint path".into());
    }
    Ok(relative.into())
}

fn resolve_edit_path(workspace: &Path, root: &Path, path: &str) -> Result<String, String> {
    let path = expand_home(Path::new(path));
    let relative = if path.is_absolute() {
        let relative = path
            .strip_prefix(workspace)
            .or_else(|_| path.strip_prefix(root))
            .map_err(|_| "Path is outside the project")?;
        path_to_js(relative)
    } else {
        path_to_js(&path)
    };
    resolve_turn_path(&relative)
}

fn git_command<'a>(root: &Path, args: &[&str]) -> Git<'a> {
    crate::util::git::git(root)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
}

fn run_git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_command(root, args).checked()
}

/// A throwaway index for writing checkpoint commits, removed when dropped.
struct PrivateIndex<'a> {
    root: &'a Path,
    path: PathBuf,
}
impl Drop for PrivateIndex<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("lock"));
    }
}
impl<'a> PrivateIndex<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            path: std::env::temp_dir().join(format!(
                "monocode-checkpoint-{}",
                crate::util::ids::new_id()
            )),
        }
    }

    /// Starts from a copy of the checkout's own index, whose stat data lets
    /// `add -A` hash only files that changed instead of the whole tree.
    /// Entries Git skips when they look unchanged (assume-unchanged,
    /// skip-worktree), conflicts and intent-to-add entries would hide edits
    /// from `add -A`, so those checkouts, and any failure, return `false` for
    /// the caller to start from HEAD.
    fn seed(&self) -> bool {
        let Ok(location) = run_git(self.root, &["rev-parse", "--git-path", "index"]) else {
            return false;
        };
        let source = self.root.join(String::from_utf8_lossy(&location).trim());
        let Ok(modified) = std::fs::metadata(&source).and_then(|meta| meta.modified()) else {
            return false;
        };
        let seeded = std::fs::copy(&source, &self.path).is_ok()
            // Git trusts an entry's stat data only when the entry is older
            // than the index file; the copy must keep the original's age.
            && std::fs::File::options()
                .write(true)
                .open(&self.path)
                .and_then(|file| file.set_modified(modified))
                .is_ok()
            && self
                .run(&["ls-files", "-v", "-z"])
                .is_ok_and(|listing| {
                    listing
                        .split(|byte| *byte == 0)
                        .filter(|entry| !entry.is_empty())
                        .all(|entry| entry.starts_with(b"H "))
                });
        if !seeded {
            let _ = std::fs::remove_file(&self.path);
        }
        seeded
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        git_command(self.root, args)
            .env("GIT_INDEX_FILE", &self.path)
            .env("GIT_AUTHOR_NAME", "MonoCode")
            .env("GIT_AUTHOR_EMAIL", "checkpoint@monocode.local")
            .env("GIT_COMMITTER_NAME", "MonoCode")
            .env("GIT_COMMITTER_EMAIL", "checkpoint@monocode.local")
            .checked()
    }

    /// `run`, with the objects and refs it writes synced to disk.
    fn durable(&self, args: &[&str]) -> Result<String, String> {
        let durable = [
            "-c",
            "core.fsync=objects,reference",
            "-c",
            "core.fsyncMethod=fsync",
        ];
        String::from_utf8(self.run(&[durable.as_slice(), args].concat())?)
            .map(|out| out.trim().to_owned())
            .map_err(|e| e.to_string())
    }

    /// Commits the index as a checkpoint and points `reference` at it.
    fn commit(&self, reference: &str) -> Result<String, String> {
        let tree = self.durable(&["write-tree"])?;
        let commit =
            self.durable(&["commit-tree", &tree, "-m", "MonoCode workspace checkpoint"])?;
        self.durable(&["update-ref", reference, &commit])?;
        Ok(commit)
    }
}

fn capture_workspace(root: &Path, reference: &str) -> Result<String, String> {
    if run_git(root, &["config", "--bool", "core.sparseCheckout"])
        .ok()
        .is_some_and(|bytes| bytes.starts_with(b"true"))
    {
        return Err("Workspace checkpoints are unavailable for sparse checkouts".into());
    }
    let index = PrivateIndex::new(root);
    if run_git(root, &["rev-parse", "--verify", "HEAD"]).is_ok() {
        if !index.seed() {
            index.run(&["read-tree", "HEAD"])?;
        }
    } else {
        index.run(&["read-tree", "--empty"])?;
    }
    index.durable(&["add", "-A", "--", "."])?;
    index.commit(reference)
}

/// Files carried into a new turn's baseline from the turn before it.
#[derive(Default)]
struct Carried {
    files: Vec<(String, Option<Blob>)>,
    edited: BTreeSet<String>,
    shared: bool,
}

/// `fresh` with each carried file put back as it was before the session's
/// pending work: its earlier blob, or absent when the session created it.
fn overlay_baseline(
    root: &Path,
    fresh: &str,
    files: &[(String, Option<Blob>)],
    reference: &str,
) -> Result<String, String> {
    let index = PrivateIndex::new(root);
    index.run(&["read-tree", fresh])?;
    for (relative, blob) in files {
        match blob {
            Some(blob) => index.run(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{},{},{relative}", blob.mode, blob.oid),
            ])?,
            None => index.run(&["update-index", "--force-remove", "--", relative])?,
        };
    }
    index.commit(reference)
}

fn changes(root: &Path, turn: &RecordedTurn) -> Result<Vec<Change>, String> {
    let before = turn.before.as_deref().ok_or("Missing turn baseline")?;
    let after = turn.after.as_deref().ok_or("Missing turn result")?;
    let args = [
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--no-abbrev",
        "-z",
    ];
    let raw = run_git(
        root,
        &[args.as_slice(), &["--raw", before, after, "--", "."]].concat(),
    )?;
    let numstat = run_git(
        root,
        &[args.as_slice(), &["--numstat", before, after, "--", "."]].concat(),
    )?;
    let mut stats = BTreeMap::new();
    for row in numstat
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
    {
        let mut fields = row.splitn(3, |byte| *byte == b'\t');
        let additions = fields.next().ok_or("Invalid checkpoint line counts")?;
        let deletions = fields.next().ok_or("Invalid checkpoint line counts")?;
        let path = fields.next().ok_or("Invalid checkpoint path")?;
        let count = |bytes: &[u8]| -> Result<i64, String> {
            if bytes == b"-" {
                return Ok(0);
            }
            String::from_utf8_lossy(bytes)
                .parse()
                .map_err(|_| "Invalid checkpoint line counts".into())
        };
        stats.insert(path.to_vec(), (count(additions)?, count(deletions)?));
    }
    let mut records = raw.split(|byte| *byte == 0).filter(|row| !row.is_empty());
    let mut out = Vec::new();
    while let Some(header) = records.next() {
        let path = records.next().ok_or("Invalid checkpoint path")?;
        let fields: Vec<_> = std::str::from_utf8(header)
            .map_err(|e| e.to_string())?
            .split_whitespace()
            .collect();
        if fields.len() != 5 || !fields[0].starts_with(':') {
            return Err("Invalid checkpoint file status".into());
        }
        let blob = |mode: &str, oid: &str| {
            (mode != "000000").then(|| Blob {
                mode: mode.into(),
                oid: oid.into(),
            })
        };
        let (additions, deletions) = stats.remove(path).ok_or("Missing checkpoint line counts")?;
        let before = blob(&fields[0][1..], fields[2]);
        let after = blob(fields[1], fields[3]);
        out.push(Change {
            relative: String::from_utf8(path.to_vec()).map_err(|e| e.to_string())?,
            status: crate::scm::change_status(before.is_some(), after.is_some()).into(),
            before,
            after,
            additions,
            deletions,
        });
    }
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

fn resolved_turn_paths(
    root: &Path,
    turn: &RecordedTurn,
    recorded: &[Change],
    head: Option<&str>,
) -> Result<Vec<String>, String> {
    let Some(head) = head.filter(|head| Some(*head) != turn.head.as_deref()) else {
        return Ok(Vec::new());
    };
    if recorded
        .iter()
        .all(|change| turn.dismissed.contains(&change.relative))
    {
        return Ok(Vec::new());
    }
    let diff = [
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--name-only",
        "-z",
    ];
    let after = turn.after.as_deref().ok_or("Missing turn result")?;
    let differs_from_result =
        git_paths(root, &[diff.as_slice(), &[after, head, "--", "."]].concat())?;
    let mut pending = git_paths(root, &[diff.as_slice(), &[head, "--", "."]].concat())?;
    pending.extend(git_paths(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )?);
    // A file is resolved when its recorded result is in HEAD, even if someone
    // edited it again, or when it is clean after a commit that included more edits.
    Ok(recorded
        .iter()
        .filter(|change| {
            !turn.dismissed.contains(&change.relative)
                && (!differs_from_result.contains(&change.relative)
                    || !pending.contains(&change.relative))
        })
        .map(|change| change.relative.clone())
        .collect())
}

fn git_paths(root: &Path, args: &[&str]) -> Result<HashSet<String>, String> {
    run_git(root, args)?
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8(path.to_vec()).map_err(|e| e.to_string()))
        .collect()
}

/// The file is back to its recorded baseline: absent when the session
/// created it, or a regular file with the earlier blob and mode.
fn reverted(root: &Path, change: &Change, hashes: &Hashes) -> bool {
    if path_contains_symlink(root, &change.relative) {
        return false;
    }
    workspace_matches(root, &change.relative, change.before.as_ref(), hashes)
}

fn workspace_matches(root: &Path, relative: &str, blob: Option<&Blob>, hashes: &Hashes) -> bool {
    let path = root.join(relative);
    match (blob, std::fs::symlink_metadata(&path)) {
        (None, Err(error)) => error.kind() == std::io::ErrorKind::NotFound,
        (Some(blob), Ok(meta)) if meta.is_file() => {
            if !matches!(blob.mode.as_str(), "100644" | "100755") {
                return false;
            }
            let mode = if file_mode(&path).is_some_and(|mode| mode & 0o111 != 0) {
                "100755"
            } else {
                "100644"
            };
            mode == blob.mode && hashes.oid(relative) == Some(blob.oid.as_str())
        }
        _ => false,
    }
}

fn restorable(root: &Path, change: &Change, hashes: &Hashes) -> bool {
    if path_contains_symlink(root, &change.relative)
        || [change.before.as_ref(), change.after.as_ref()]
            .into_iter()
            .flatten()
            .any(|blob| !matches!(blob.mode.as_str(), "100644" | "100755"))
    {
        return false;
    }
    workspace_matches(root, &change.relative, change.after.as_ref(), hashes)
}

/// How many paths one `hash-object` run takes, keeping its command line short.
const HASH_BATCH: usize = 256;

/// The blob ids of the regular files a status read compares against the
/// recorded ones, hashed in batches instead of one process per file and check.
struct Hashes {
    oids: HashMap<String, String>,
}
impl Hashes {
    fn of<'a>(root: &Path, changes: impl Iterator<Item = &'a Change>) -> Self {
        let files: Vec<&str> = changes
            .map(|change| change.relative.as_str())
            .filter(|relative| {
                std::fs::symlink_metadata(root.join(relative)).is_ok_and(|meta| meta.is_file())
                    && !path_contains_symlink(root, relative)
            })
            .collect();
        let mut oids = HashMap::new();
        for batch in files.chunks(HASH_BATCH) {
            let hashed = run_git(root, &[&["hash-object", "--"], batch].concat())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .ok()
                .filter(|out| out.lines().count() == batch.len());
            match hashed {
                Some(out) => oids.extend(
                    batch
                        .iter()
                        .zip(out.lines())
                        .map(|(relative, oid)| ((*relative).to_owned(), oid.trim().to_owned())),
                ),
                // A file that vanished or cannot be read fails the whole run.
                None => oids.extend(batch.iter().filter_map(|relative| {
                    let oid = run_git(root, &["hash-object", "--", relative]).ok()?;
                    Some((
                        (*relative).to_owned(),
                        String::from_utf8_lossy(&oid).trim().to_owned(),
                    ))
                })),
            }
        }
        Self { oids }
    }

    fn oid(&self, relative: &str) -> Option<&str> {
        self.oids.get(relative).map(String::as_str)
    }
}

fn read_blob(root: &Path, blob: Option<&Blob>) -> Result<FileState, String> {
    let Some(blob) = blob else {
        return Ok(FileState::Missing);
    };
    if blob.mode == "160000" {
        return Ok(FileState::Contents(
            format!("Subproject commit {}\n", blob.oid).into_bytes(),
        ));
    }
    let size = run_git(root, &["cat-file", "-s", &blob.oid])?;
    let size: u64 = String::from_utf8_lossy(&size)
        .trim()
        .parse()
        .map_err(|_| "Invalid checkpoint blob size")?;
    if size > MAX_TEXT_FILE_BYTES {
        return Ok(FileState::Skipped);
    }
    Ok(FileState::Contents(run_git(
        root,
        &["cat-file", "blob", &blob.oid],
    )?))
}

fn read_review(dir: &Path) -> Result<Option<TurnReview>, String> {
    match std::fs::read(dir.join("turn-review.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_review(dir: &Path, review: &TurnReview) -> Result<(), String> {
    write_json(&dir.join("turn-review.json"), review)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let parent = path.parent().ok_or("Invalid checkpoint metadata path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    crate::util::fsx::write_private(path, &bytes).map_err(|e| e.to_string())
}

/// A turn id for `begin_turn`.
pub fn new_turn_id() -> String {
    crate::util::ids::new_id()
}

fn project_root(cwd: &str) -> Result<PathBuf, String> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return Err("cwd is required".into());
    }
    let root = expand_home(Path::new(trimmed));
    if !root.is_dir() {
        return Err(format!("{}: Not a directory", root.display()));
    }
    Ok(root)
}

fn validate_id(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!("Invalid {label} id"));
    }
    Ok(())
}

fn path_contains_symlink(root: &Path, relative: &str) -> bool {
    let mut current = root.to_path_buf();
    for part in relative.split('/') {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file() && !meta.file_type().is_symlink())
        .map(|meta| meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

fn state_is_binary(state: &FileState) -> bool {
    matches!(state, FileState::Contents(bytes) if bytes.contains(&0))
}

fn state_text(state: FileState) -> String {
    match state {
        FileState::Contents(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        FileState::Missing | FileState::Skipped => String::new(),
    }
}
