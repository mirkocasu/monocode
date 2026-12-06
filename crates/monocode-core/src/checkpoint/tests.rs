use super::*;

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("monocode-turn-test-{}", crate::util::ids::new_id()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]).unwrap();
        run_git(&repo, &["config", "user.name", "Test"]).unwrap();
        run_git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        run_git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(repo.join("a.txt"), "original\n").unwrap();
        std::fs::write(repo.join("delete.txt"), "remove me\n").unwrap();
        run_git(&repo, &["add", "."]).unwrap();
        run_git(&repo, &["commit", "-m", "initial"]).unwrap();
        Self {
            store: Store::new(dir.join("checkpoints")),
            dir,
            repo,
        }
    }
    fn cwd(&self) -> &str {
        self.repo.to_str().unwrap()
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn records_shell_changes_and_preserves_the_index_head_and_saved_result() {
    let f = Fixture::new();
    f.write("a.txt", "user change\n");
    f.write("user.txt", "existing untracked work\n");
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    let head = run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    // No structured edit events: the actual file state is authoritative.
    f.write("a.txt", "user change\nagent change\n");
    f.write("new.txt", "one\ntwo\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "delete.txt", "new.txt"]
    );
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (1, 0)
    );
    assert!(status.files.iter().all(|file| file.exact && file.undoable));
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert_eq!(run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap(), head);

    f.write("a.txt", "a later editor change\n");
    // Reopening the store proves the review survives a restart and never reads
    // later contents as though they were this turn's result.
    let reopened = Store::new(f.dir.join("checkpoints"));
    let diff = reopened.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original.as_ref(), "user change\n");
    assert_eq!(diff.current.as_ref(), "user change\nagent change\n");
    let status = reopened.status("session", f.cwd()).unwrap();
    assert!(status.files[0].exact);
    assert!(!status.files[0].undoable);
    assert!(reopened.undo("session", f.cwd(), None).is_err());
    assert!(f.repo.join("new.txt").exists());
    assert!(!f.repo.join("delete.txt").exists());
}

#[test]
fn pending_work_carries_into_later_turns_until_kept_undone_or_committed() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "original\nfirst turn\n");
    f.write("new.txt", "created\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    f.write("a.txt", "first turn\nsecond turn\n");
    f.store.finish_turn("session", f.cwd(), "second").unwrap();
    // A turn without edits still shows the session's work.
    f.store.begin_turn("session", f.cwd(), "third").unwrap();
    f.store.finish_turn("session", f.cwd(), "third").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.additions, file.deletions))
            .collect::<Vec<_>>(),
        [("a.txt", 2, 1), ("new.txt", 1, 0)]
    );
    let diff = f.store.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original.as_ref(), "original\n");
    assert_eq!(diff.current.as_ref(), "first turn\nsecond turn\n");
    assert!(status.files.iter().all(|file| file.undoable));

    // Undo reverts the whole session, including files from earlier turns.
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "original\n"
    );
    assert!(!f.repo.join("new.txt").exists());
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
}

#[test]
fn files_discarded_outside_the_app_leave_the_review_for_good() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("new.txt", "created\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 3);
    // The Git panel's Discard: restore tracked files, remove the new one.
    run_git(&f.repo, &["checkout", "--", "a.txt", "delete.txt"]).unwrap();
    std::fs::remove_file(f.repo.join("new.txt")).unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    // A later edit outside a turn does not bring the old diff back.
    f.write("a.txt", "agent\n");
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn discarding_one_file_keeps_the_others_pending() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("b.txt", "agent b\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    run_git(&f.repo, &["checkout", "--", "a.txt"]).unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|f| f.relative.as_str())
            .collect::<Vec<_>>(),
        ["b.txt"]
    );
}

#[test]
fn kept_committed_and_untouched_files_start_each_turn_fresh() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("b.txt", "agent b\n");
    f.write("c.txt", "agent c\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.keep("session", f.cwd(), Some("b.txt")).unwrap();
    run_git(&f.repo, &["add", "c.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "c"]).unwrap();
    f.write("user.txt", "edited between turns\n");
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    f.write("b.txt", "agent b\nagain\n");
    f.store.finish_turn("session", f.cwd(), "second").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.additions, file.deletions))
            .collect::<Vec<_>>(),
        // a.txt carries over; b.txt was kept, so only its new line counts;
        // the commit took c.txt and nobody's turn wrote user.txt.
        [("a.txt", 1, 1), ("b.txt", 1, 0)]
    );
}

#[test]
fn continuing_an_unfinished_turn_preserves_its_baseline_and_edit_evidence() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("other", f.cwd(), "other").unwrap();
    f.write("a.txt", "session edit\n");
    f.store
        .capture("session", f.cwd(), &["a.txt".into()])
        .unwrap();
    f.write("foreign.txt", "other session\n");
    // The UI reloads before it can finish the first checkpoint, then continues.
    let reopened = Store::new(f.dir.join("checkpoints"));
    reopened.begin_turn("session", f.cwd(), "continue").unwrap();
    reopened
        .finish_turn("session", f.cwd(), "continue")
        .unwrap();
    let status = reopened.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(!status.files[0].undoable);
    let diff = reopened.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original.as_ref(), "original\n");
    assert_eq!(diff.current.as_ref(), "session edit\n");
}

#[test]
fn overlapping_turns_keep_exact_diffs_but_cannot_restore_shared_work() {
    let f = Fixture::new();
    f.write("a.txt", "top\n\nbottom\n");
    f.store.begin_turn("a", f.cwd(), "first").unwrap();
    f.store.begin_turn("b", f.cwd(), "second").unwrap();
    f.write("a.txt", "top edited by a\n\nbottom edited by b\n");
    for id in ["a", "b"] {
        f.store.capture(id, f.cwd(), &["a.txt".into()]).unwrap();
    }
    f.store.finish_turn("a", f.cwd(), "first").unwrap();
    f.store.finish_turn("b", f.cwd(), "second").unwrap();
    for id in ["a", "b"] {
        let status = f.store.status(id, f.cwd()).unwrap();
        assert_eq!(
            (status.files[0].additions, status.files[0].deletions),
            (2, 2)
        );
        assert!(status.files[0].exact);
        assert!(!status.files[0].undoable);
        assert!(f.store.undo(id, f.cwd(), None).is_err());
        assert_eq!(
            f.store
                .file_diff(id, f.cwd(), "a.txt")
                .unwrap()
                .current
                .as_ref(),
            "top edited by a\n\nbottom edited by b\n"
        );
    }
}

#[test]
fn abandoned_turns_from_exited_processes_do_not_share_later_turns() {
    let f = Fixture::new();
    f.store.begin_turn("crashed", f.cwd(), "first").unwrap();
    f.store.begin_turn("legacy", f.cwd(), "second").unwrap();
    let crashed = f.store.session_dir("crashed");
    let mut review = read_review(&crashed).unwrap().unwrap();
    review
        .active
        .as_mut()
        .unwrap()
        .owner
        .as_mut()
        .unwrap()
        .launch = "exited".into();
    write_review(&crashed, &review).unwrap();
    let legacy = f.store.session_dir("legacy");
    let mut review = read_review(&legacy).unwrap().unwrap();
    review.active.as_mut().unwrap().owner = None;
    write_review(&legacy, &review).unwrap();

    f.store.begin_turn("live", f.cwd(), "third").unwrap();
    f.write("a.txt", "edited from the shell\n");
    f.store.finish_turn("live", f.cwd(), "third").unwrap();
    let status = f.store.status("live", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(status.files[0].undoable);
}

#[cfg(target_os = "macos")]
#[test]
fn a_turn_owner_whose_pid_was_reused_is_not_running() {
    let f = Fixture::new();
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let stamp = crate::resources::identity(other.id()).unwrap();
    let owned_by = |started: &str| {
        f.store.begin_turn("other", f.cwd(), "first").unwrap();
        let dir = f.store.session_dir("other");
        let mut review = read_review(&dir).unwrap().unwrap();
        review.active.as_mut().unwrap().owner = Some(TurnOwner {
            pid: other.id(),
            launch: "another launch".into(),
            started: Some(started.into()),
        });
        write_review(&dir, &review).unwrap();
        f.store.begin_turn("live", f.cwd(), "second").unwrap();
        let shared = read_review(&f.store.session_dir("live"))
            .unwrap()
            .unwrap()
            .active
            .unwrap()
            .shared;
        f.store.forget("other").unwrap();
        f.store.forget("live").unwrap();
        shared
    };
    let alive = owned_by(&stamp);
    let reused = owned_by("1:0:0");
    let _ = other.kill();
    let _ = other.wait();
    assert!(alive);
    assert!(!reused);
}

#[test]
fn shared_turns_only_review_files_with_their_own_successful_edit_events() {
    let f = Fixture::new();
    f.store.begin_turn("reader", f.cwd(), "first").unwrap();
    f.store.begin_turn("writer", f.cwd(), "second").unwrap();
    f.write("a.txt", "edited by the writer\n");
    f.store
        .capture("writer", f.cwd(), &["a.txt".into()])
        .unwrap();
    // The reader's temporary test fixture is removed before it finishes.
    f.write("temporary.txt", "temporary test\n");
    f.store
        .capture("reader", f.cwd(), &["temporary.txt".into()])
        .unwrap();
    std::fs::remove_file(f.repo.join("temporary.txt")).unwrap();
    f.store.finish_turn("reader", f.cwd(), "first").unwrap();
    f.store.finish_turn("writer", f.cwd(), "second").unwrap();

    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(reopened.status("reader", f.cwd()).unwrap().files.is_empty());
    let status = reopened.status("writer", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(!status.files[0].undoable);
    // The complete workspace recording is retained separately from attribution.
    assert_eq!(
        reopened
            .file_diff("reader", f.cwd(), "a.txt")
            .unwrap()
            .current
            .as_ref(),
        "edited by the writer\n"
    );
}

#[test]
fn shared_turns_with_different_edits_do_not_claim_each_others_files() {
    let f = Fixture::new();
    f.store.begin_turn("a", f.cwd(), "first").unwrap();
    f.store.begin_turn("b", f.cwd(), "second").unwrap();
    f.write("a.txt", "edited by a\n");
    // Windows strips trailing spaces from file names, so only the leading
    // space can be exercised there.
    let literal = if cfg!(windows) {
        " literal name .txt"
    } else {
        " literal name .txt "
    };
    f.write(literal, "edited by b\n");
    f.store.capture("a", f.cwd(), &["a.txt".into()]).unwrap();
    f.store
        .capture(
            "b",
            f.cwd(),
            &[f.repo.join(literal).to_string_lossy().into()],
        )
        .unwrap();
    f.store.finish_turn("a", f.cwd(), "first").unwrap();
    f.store.finish_turn("b", f.cwd(), "second").unwrap();
    for (id, relative) in [("a", "a.txt"), ("b", literal)] {
        let status = f.store.status(id, f.cwd()).unwrap();
        assert_eq!(status.files.len(), 1);
        assert_eq!(status.files[0].relative, relative);
    }
}

#[test]
fn old_shared_recordings_without_edit_evidence_do_not_claim_workspace_changes() {
    let f = Fixture::new();
    f.store.begin_turn("reader", f.cwd(), "first").unwrap();
    f.store.begin_turn("writer", f.cwd(), "second").unwrap();
    f.write("a.txt", "foreign change\n");
    f.store.finish_turn("reader", f.cwd(), "first").unwrap();
    let path = f.dir.join("checkpoints/reader/turn-review.json");
    let mut review: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    review["latest"].as_object_mut().unwrap().remove("edited");
    std::fs::write(path, serde_json::to_vec(&review).unwrap()).unwrap();
    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(reopened.status("reader", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn nested_turns_share_work_but_sibling_path_prefixes_do_not() {
    let f = Fixture::new();
    f.write("nested/a.txt", "child baseline\n");
    f.write("nested-other/a.txt", "sibling baseline\n");
    let child = f.repo.join("nested");
    let sibling = f.repo.join("nested-other");
    let child_cwd = child.to_str().unwrap();
    let sibling_cwd = sibling.to_str().unwrap();

    f.store.begin_turn("child", child_cwd, "first").unwrap();
    f.store.begin_turn("sibling", sibling_cwd, "first").unwrap();
    f.write("nested/a.txt", "independent child change\n");
    f.store.finish_turn("child", child_cwd, "first").unwrap();
    let status = f.store.status("child", child_cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert!(status.files[0].undoable);
    f.store
        .finish_turn("sibling", sibling_cwd, "first")
        .unwrap();

    f.store.begin_turn("parent", f.cwd(), "second").unwrap();
    f.store.begin_turn("child", child_cwd, "second").unwrap();
    f.write("nested/a.txt", "shared parent and child change\n");
    f.store
        .capture("parent", f.cwd(), &["nested/a.txt".into()])
        .unwrap();
    f.store
        .capture("child", child_cwd, &["a.txt".into()])
        .unwrap();
    f.store.finish_turn("parent", f.cwd(), "second").unwrap();
    f.store.finish_turn("child", child_cwd, "second").unwrap();
    for (id, cwd) in [("parent", f.cwd()), ("child", child_cwd)] {
        let status = f.store.status(id, cwd).unwrap();
        assert_eq!(status.files.len(), 1);
        assert!(status.files[0].exact);
        assert!(!status.files[0].undoable);
        assert!(f.store.undo(id, cwd, None).is_err());
    }
}

#[test]
fn undo_restores_only_recorded_files_and_keep_retains_history() {
    let f = Fixture::new();
    f.write("user.txt", "user baseline\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("user.txt", "user baseline\nagent addition\n");
    f.write("new.txt", "created\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.write("unrelated.txt", "later work\n");
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    f.store.keep("session", f.cwd(), Some("a.txt")).unwrap();
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "agent\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("user.txt")).unwrap(),
        "user baseline\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("delete.txt")).unwrap(),
        "remove me\n"
    );
    assert!(f.repo.join("unrelated.txt").exists());
    assert!(!f.repo.join("new.txt").exists());
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
    f.store.forget("session").unwrap();
    assert!(run_git(
        &f.repo,
        &["for-each-ref", "refs/monocode/checkpoints/session/"]
    )
    .unwrap()
    .is_empty());
}

#[test]
fn failures_and_incomplete_turns_never_fall_back_to_the_previous_result() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    assert!(f
        .store
        .status("session", f.cwd())
        .unwrap_err()
        .contains("without a final"));
    // Stale completion from a cancelled turn must not settle a newer turn.
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert!(f.store.status("session", f.cwd()).is_err());
    run_git(&f.repo, &["config", "core.sparseCheckout", "true"]).unwrap();
    assert!(f.store.finish_turn("session", f.cwd(), "second").is_err());
    assert!(f
        .store
        .status("session", f.cwd())
        .unwrap_err()
        .contains("sparse"));
    run_git(&f.repo, &["config", "core.sparseCheckout", "false"]).unwrap();
    f.store.begin_turn("session", f.cwd(), "third").unwrap();
    f.store.finish_turn("session", f.cwd(), "third").unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn records_empty_binary_and_unusual_paths_without_the_old_file_limit() {
    let f = Fixture::new();
    f.write(".gitignore", "ignored/\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("ignored/file.txt", "ignored\n");
    for index in 0..501 {
        f.write(&format!("new/{index}.txt"), "");
    }
    f.write("binary.bin", "\0binary");
    let path = if cfg!(windows) {
        "café name.txt"
    } else {
        "café\tname\n.txt"
    };
    f.write(path, "new\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 503);
    assert!(status
        .files
        .iter()
        .any(|file| file.relative == path && file.additions == 1));
    assert!(
        f.store
            .file_diff("session", f.cwd(), "binary.bin")
            .unwrap()
            .binary
    );
    assert_eq!(
        f.store
            .file_diff("session", f.cwd(), path)
            .unwrap()
            .current
            .as_ref(),
        "new\n"
    );
}

#[test]
fn commits_during_the_turn_clear_review_but_preserve_the_recorded_diff() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "committed during the turn\n");
    run_git(&f.repo, &["add", "."]).unwrap();
    run_git(&f.repo, &["commit", "-m", "agent changes"]).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert!(run_git(&f.repo, &["status", "--porcelain"])
        .unwrap()
        .is_empty());
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    let diff = f.store.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original.as_ref(), "original\n");
    assert_eq!(diff.current.as_ref(), "committed during the turn\n");
}

#[test]
fn commits_after_the_turn_clear_modified_created_and_deleted_files() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.write("new.txt", "new file\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 3);

    // The commit can include further edits made after the recorded turn.
    f.write("a.txt", "agent change\nuser addition\n");
    run_git(&f.repo, &["add", "-A"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_eq!(
        f.store
            .file_diff("session", f.cwd(), "a.txt")
            .unwrap()
            .current
            .as_ref(),
        "agent change\n"
    );
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
}

#[test]
fn unrelated_and_partial_commits_preserve_pending_files_and_exact_counts() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.write("new.txt", "new file\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();

    f.write("unrelated.txt", "other work\n");
    run_git(&f.repo, &["add", "unrelated.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "unrelated work"]).unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 2);

    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept one file"]).unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "new.txt");
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (1, 0)
    );
    assert!(status.files[0].exact);
    assert!(!status.files[0].undoable);
}

#[test]
fn committing_only_part_of_a_files_changes_keeps_it_pending() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first change\nsecond change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first change\n");
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept part of the file"]).unwrap();
    f.write("a.txt", "first change\nsecond change\n");
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (2, 1)
    );
}

#[test]
fn committed_results_do_not_reappear_after_later_edits_or_restarts() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    // A later edit must not keep the already committed turn's card alive.
    f.write("a.txt", "later editor change\n");
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());

    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "later work"]).unwrap();
    f.write("a.txt", "another editor change\n");
    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(reopened
        .status("session", f.cwd())
        .unwrap()
        .files
        .is_empty());
    assert_eq!(
        reopened
            .file_diff("session", f.cwd(), "a.txt")
            .unwrap()
            .current
            .as_ref(),
        "agent change\n"
    );
}

#[test]
fn presentation_status_never_writes_the_recording_index_head_or_dirty_files() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(
        f.store
            .status_readonly("session", f.cwd())
            .unwrap()
            .files
            .len(),
        1
    );
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    f.write("a.txt", "later user edit\n");
    f.write("user.txt", "untracked user work\n");
    let review = f.store.session_dir("session").join("turn-review.json");
    let recording = std::fs::read(&review).unwrap();
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    let head = run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap();
    assert!(f
        .store
        .status_readonly("session", f.cwd())
        .unwrap()
        .files
        .is_empty());
    assert_eq!(std::fs::read(&review).unwrap(), recording);
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert_eq!(run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "later user edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("user.txt")).unwrap(),
        "untracked user work\n"
    );
    // The ordinary review read still durably dismisses accepted paths.
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_ne!(std::fs::read(&review).unwrap(), recording);
}

#[test]
fn presentation_status_reads_the_latest_native_or_original_desktop_session_id_in_place() {
    let f = Fixture::new();
    let desktop = "44f70dd0-6ad2-47f0-baea-aebad5f36d2c";
    let aliases = vec!["42".to_string(), desktop.to_string()];
    f.store.begin_turn(desktop, f.cwd(), "desktop").unwrap();
    f.write("a.txt", "desktop result\n");
    f.store.finish_turn(desktop, f.cwd(), "desktop").unwrap();
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "a.txt"
    );
    assert!(!f.store.session_dir("42").exists());
    f.store.begin_turn("42", f.cwd(), "native").unwrap();
    f.write("delete.txt", "native result\n");
    f.store.finish_turn("42", f.cwd(), "native").unwrap();
    let set_time = |session: &str, seconds| {
        std::fs::File::options()
            .write(true)
            .open(f.store.session_dir(session).join("turn-review.json"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .unwrap();
    };
    set_time(desktop, 1_000);
    set_time("42", 2_000);
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "delete.txt"
    );
    set_time(desktop, 3_000);
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "a.txt"
    );
}

#[test]
fn commits_clear_review_in_nested_workspaces_and_repositories_without_head() {
    let f = Fixture::new();
    let nested = f.repo.join("nested");
    let unborn = f.dir.join("unborn");
    std::fs::create_dir(&nested).unwrap();
    std::fs::create_dir(&unborn).unwrap();
    run_git(&unborn, &["init"]).unwrap();
    run_git(&unborn, &["config", "user.name", "Test"]).unwrap();
    run_git(&unborn, &["config", "user.email", "test@example.invalid"]).unwrap();

    for (session, root) in [("nested", nested), ("unborn", unborn)] {
        let cwd = root.to_str().unwrap();
        let pending = "café pending.txt";
        f.store.begin_turn(session, cwd, "first").unwrap();
        std::fs::write(root.join("committed.txt"), "accepted\n").unwrap();
        std::fs::write(root.join(pending), "pending\n").unwrap();
        f.store.finish_turn(session, cwd, "first").unwrap();
        run_git(&root, &["add", "committed.txt"]).unwrap();
        run_git(&root, &["commit", "-m", "accept one file"]).unwrap();
        let status = f.store.status(session, cwd).unwrap();
        assert_eq!(status.files.len(), 1);
        assert_eq!(status.files[0].relative, pending);
        run_git(&root, &["add", pending]).unwrap();
        run_git(&root, &["commit", "-m", "accept remaining work"]).unwrap();
        assert!(f.store.status(session, cwd).unwrap().files.is_empty());
    }
}

#[test]
fn linked_worktrees_have_independent_recordings_and_indexes() {
    let f = Fixture::new();
    let linked = f.dir.join("linked");
    run_git(
        &f.repo,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    )
    .unwrap();
    let cwd = linked.to_str().unwrap();
    let git_dir = run_git(&linked, &["rev-parse", "--absolute-git-dir"]).unwrap();
    let index_path = PathBuf::from(String::from_utf8(git_dir).unwrap().trim()).join("index");
    let index = std::fs::read(&index_path).unwrap();
    f.store.begin_turn("main", f.cwd(), "first").unwrap();
    f.store.begin_turn("linked", cwd, "second").unwrap();
    f.write("a.txt", "main change\n");
    std::fs::write(linked.join("delete.txt"), "linked change\n").unwrap();
    f.store.finish_turn("main", f.cwd(), "first").unwrap();
    f.store.finish_turn("linked", cwd, "second").unwrap();
    assert_eq!(
        f.store.status("main", f.cwd()).unwrap().files[0].relative,
        "a.txt"
    );
    let status = f.store.status("linked", cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "delete.txt");
    assert!(status.files[0].undoable);
    assert_eq!(std::fs::read(&index_path).unwrap(), index);
    f.store.undo("linked", cwd, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "main change\n"
    );
}

#[cfg(unix)]
#[test]
fn preserves_literal_paths_and_records_modes_and_symlinks_safely() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::new();
    run_git(&f.repo, &["config", "core.fileMode", "true"]).unwrap();
    let path = " literal => name .txt ";
    f.write(path, "baseline\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write(path, "changed\n");
    std::fs::set_permissions(f.repo.join("a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(f.repo.join("delete.txt"), f.repo.join("renamed.txt")).unwrap();
    symlink("a.txt", f.repo.join("link.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 5);
    let link = status
        .files
        .iter()
        .find(|file| file.relative == "link.txt")
        .unwrap();
    assert!(link.exact);
    assert!(!link.undoable);
    let diff = f.store.file_diff("session", f.cwd(), path).unwrap();
    assert_eq!(diff.original.as_ref(), "baseline\n");
    assert_eq!(diff.current.as_ref(), "changed\n");
    f.store.undo("session", f.cwd(), Some(path)).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join(path)).unwrap(),
        "baseline\n"
    );
    f.store.undo("session", f.cwd(), Some("a.txt")).unwrap();
    assert_eq!(file_mode(&f.repo.join("a.txt")).unwrap() & 0o111, 0);
    for path in ["../a.txt", "/a.txt", "a/../a.txt", "./a.txt", ".git/config"] {
        assert!(f.store.file_diff("session", f.cwd(), path).is_err());
    }
}

#[test]
fn checkpoints_scope_nested_workspaces_and_repositories_without_head() {
    let f = Fixture::new();
    f.write("nested/a.txt", "nested\n");
    let cwd = f.repo.join("nested");
    let cwd = cwd.to_str().unwrap();
    f.store.begin_turn("nested", cwd, "first").unwrap();
    f.write("nested/a.txt", "nested\nchanged\n");
    f.write("a.txt", "outside scope\n");
    f.store.finish_turn("nested", cwd, "first").unwrap();
    let status = f.store.status("nested", cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert_eq!(
        f.store
            .file_diff("nested", cwd, "a.txt")
            .unwrap()
            .current
            .as_ref(),
        "nested\nchanged\n"
    );
    f.store.undo("nested", cwd, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "outside scope\n"
    );

    let unborn = f.dir.join("unborn");
    std::fs::create_dir(&unborn).unwrap();
    run_git(&unborn, &["init"]).unwrap();
    let cwd = unborn.to_str().unwrap();
    f.store.begin_turn("unborn", cwd, "first").unwrap();
    std::fs::write(unborn.join("new.txt"), "new\n").unwrap();
    f.store.finish_turn("unborn", cwd, "first").unwrap();
    assert_eq!(f.store.status("unborn", cwd).unwrap().files[0].additions, 1);
    f.store.undo("unborn", cwd, None).unwrap();
    assert!(!unborn.join("new.txt").exists());
}

#[cfg(unix)]
#[test]
fn a_folder_without_git_records_nothing_whatever_the_language() {
    const CHILD: &str = "MONOCODE_CHECKPOINT_LOCALE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Gettext builds of git (Homebrew's) answer in the inherited locale.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "checkpoint::tests::a_folder_without_git_records_nothing_whatever_the_language",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("LC_ALL", "it_IT.UTF-8")
            .env("LANG", "it_IT.UTF-8")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let store = Store::new(dir.path().join("checkpoints"));
    store
        .begin_turn("session", plain.to_str().unwrap(), "first")
        .unwrap();
    assert!(read_review(&store.session_dir("session"))
        .unwrap()
        .is_none());
}

fn refs_of(f: &Fixture, session: &str) -> Vec<String> {
    let listing = run_git(
        &f.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/monocode/checkpoints/{session}/"),
        ],
    )
    .unwrap();
    String::from_utf8(listing)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn repositories_checkpoint_in_parallel_but_one_repository_takes_turns() {
    let a = Fixture::new();
    let b = Fixture::new();
    let store = Store::new(a.dir.join("shared-checkpoints"));
    let waits = |cwd: String, session: &'static str| {
        let store = store.clone();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            store.begin_turn(session, &cwd, "first").unwrap();
            done.send(()).unwrap();
        });
        finished
    };
    let nested = a.repo.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let submodule = a.repo.join("vendor").join("sub");
    std::fs::create_dir_all(&submodule).unwrap();
    run_git(&submodule, &["init"]).unwrap();
    run_git(&submodule, &["config", "user.name", "Test"]).unwrap();
    run_git(
        &submodule,
        &["config", "user.email", "test@example.invalid"],
    )
    .unwrap();
    let waiting = store
        .exclusive(a.cwd(), || {
            let other_repository = waits(b.cwd().to_owned(), "other");
            other_repository
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("a capture in another repository waits for this one");
            let same_repository = waits(nested.to_str().unwrap().to_owned(), "same");
            let inner_repository = waits(submodule.to_str().unwrap().to_owned(), "inner");
            assert!(
                same_repository
                    .recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "a folder of the locked repository must wait"
            );
            assert!(
                inner_repository
                    .recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "a repository inside the locked one must wait: their turns mark each other shared"
            );
            Ok([same_repository, inner_repository])
        })
        .unwrap();
    for capture in waiting {
        capture
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the waiting capture runs once the lock is released");
    }
}

#[test]
fn the_private_index_starts_from_the_checkouts_index_with_its_stat_data() {
    let f = Fixture::new();
    let stat_sizes = |index: &PrivateIndex| {
        let listing = index.run(&["ls-files", "--debug"]).unwrap();
        String::from_utf8(listing)
            .unwrap()
            .lines()
            .filter_map(|line| line.trim().strip_prefix("size: "))
            .filter_map(|line| line.split_whitespace().next()?.parse::<u64>().ok())
            .collect::<Vec<_>>()
    };
    let fresh = PrivateIndex::new(&f.repo);
    fresh.run(&["read-tree", "HEAD"]).unwrap();
    assert!(stat_sizes(&fresh).iter().all(|size| *size == 0));

    let seeded = PrivateIndex::new(&f.repo);
    assert!(seeded.seed());
    let sizes = stat_sizes(&seeded);
    assert_eq!(sizes.len(), 2);
    assert!(sizes.iter().all(|size| *size > 0), "{sizes:?}");
}

#[test]
fn a_seeded_snapshot_still_sees_edits_to_files_git_was_told_to_ignore() {
    let f = Fixture::new();
    run_git(&f.repo, &["update-index", "--assume-unchanged", "a.txt"]).unwrap();
    assert!(!PrivateIndex::new(&f.repo).seed());
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "edited behind the flag\n");
    f.write("new.txt", "created\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "new.txt"]
    );
}

#[test]
fn a_snapshot_from_the_seeded_index_matches_the_working_tree_and_leaves_the_index_alone() {
    let f = Fixture::new();
    f.write("staged.txt", "staged only\n");
    run_git(&f.repo, &["add", "staged.txt"]).unwrap();
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    std::fs::remove_file(f.repo.join("staged.txt")).unwrap();
    f.write("a.txt", "changed\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.status.as_str()))
            .collect::<Vec<_>>(),
        [("a.txt", "modified"), ("staged.txt", "deleted")]
    );
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
}

#[test]
fn only_the_newest_turns_keep_their_refs_and_the_review_still_works() {
    let f = Fixture::new();
    for turn in 0..(KEPT_TURNS + 1) {
        let id = format!("turn{turn}");
        f.store.begin_turn("session", f.cwd(), &id).unwrap();
        f.write("a.txt", &format!("edit {turn}\n"));
        f.store.finish_turn("session", f.cwd(), &id).unwrap();
        // Commit dates have one-second resolution; keep turns apart.
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    let refs = refs_of(&f, "session");
    assert_eq!(refs.len(), KEPT_TURNS * 2, "{refs:?}");
    let last = format!("turn{KEPT_TURNS}");
    assert!(refs.iter().any(|name| name.contains(&last)));
    assert!(refs.iter().all(|name| !name.contains("/turn0/")));
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert!(status.files[0].undoable);
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "original\n"
    );
}

#[test]
fn a_failed_forget_keeps_the_recordings_for_a_retry() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "changed\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let hidden = f.dir.join("hidden-git");
    std::fs::rename(f.repo.join(".git"), &hidden).unwrap();
    assert!(f.store.forget("session").is_err());
    assert!(f.store.session_dir("session").exists());
    std::fs::rename(&hidden, f.repo.join(".git")).unwrap();
    f.store.forget("session").unwrap();
    assert!(!f.store.session_dir("session").exists());
    assert!(refs_of(&f, "session").is_empty());
}

#[test]
fn one_hash_run_covers_many_files_and_one_unreadable_file_spares_the_rest() {
    let f = Fixture::new();
    let names: Vec<String> = (0..HASH_BATCH + 10).map(|n| format!("f{n}.txt")).collect();
    for name in &names {
        f.write(name, &format!("content of {name}\n"));
    }
    let change = |relative: &str| Change {
        relative: relative.into(),
        before: None,
        after: None,
        status: "added".into(),
        additions: 0,
        deletions: 0,
    };
    let changes: Vec<_> = names.iter().map(|name| change(name)).collect();
    let hashes = Hashes::of(&f.repo, changes.iter());
    for name in &names {
        let expected = run_git(&f.repo, &["hash-object", "--", name]).unwrap();
        assert_eq!(
            hashes.oid(name),
            Some(String::from_utf8(expected).unwrap().trim())
        );
    }
    assert_eq!(hashes.oid("missing.txt"), None);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = f.repo.join(&names[3]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&locked).is_err() {
            let hashes = Hashes::of(&f.repo, changes.iter());
            assert_eq!(hashes.oid(&names[3]), None);
            assert!(hashes.oid(&names[4]).is_some());
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn sessions_with_unchanged_reviews_are_not_parsed_again_when_looking_for_running_turns() {
    let f = Fixture::new();
    f.store.begin_turn("other", f.cwd(), "first").unwrap();
    let root = std::fs::canonicalize(&f.repo).unwrap();
    let review = f.store.session_dir("other").join("turn-review.json");
    let backdate = |at: SystemTime| {
        std::fs::File::options()
            .write(true)
            .open(&review)
            .unwrap()
            .set_modified(at)
            .unwrap();
    };
    let old = SystemTime::now() - std::time::Duration::from_secs(60);
    backdate(old);
    let dirs = f.store.active_turns(&root, "session").unwrap();
    assert_eq!(dirs, [f.store.session_dir("other")]);

    // Same size and time, unreadable content: only a cache can still answer.
    let length = std::fs::metadata(&review).unwrap().len() as usize;
    std::fs::write(&review, vec![b'x'; length]).unwrap();
    backdate(old);
    assert_eq!(f.store.active_turns(&root, "session").unwrap(), dirs);

    backdate(old + std::time::Duration::from_secs(1));
    assert!(f.store.active_turns(&root, "session").is_err());
}

#[test]
fn sweeping_forgets_the_recordings_of_sessions_that_no_longer_exist() {
    let f = Fixture::new();
    for session in ["live", "orphan"] {
        f.store.begin_turn(session, f.cwd(), "first").unwrap();
        f.write("a.txt", &format!("{session}\n"));
        f.store.finish_turn(session, f.cwd(), "first").unwrap();
    }
    let remote = f.dir.join("checkpoints/-12");
    std::fs::create_dir_all(&remote).unwrap();
    let refs = |session: &str| {
        run_git(
            &f.repo,
            &[
                "for-each-ref",
                &format!("refs/monocode/checkpoints/{session}/"),
            ],
        )
        .unwrap()
    };
    assert!(!refs("orphan").is_empty());

    let failed = f.store.sweep(|| Err("database closed".into()));
    assert_eq!(failed, 0);
    assert!(f.dir.join("checkpoints/orphan").exists());

    let forgotten = f.store.sweep(|| Ok(HashSet::from(["live".to_string()])));

    assert_eq!(forgotten, 1);
    assert!(!f.dir.join("checkpoints/orphan").exists());
    assert!(refs("orphan").is_empty());
    assert!(f.dir.join("checkpoints/live").exists());
    assert!(!refs("live").is_empty());
    assert!(remote.exists());
}

#[test]
fn sweeping_a_store_with_nothing_recorded_does_not_ask_for_the_sessions() {
    let f = Fixture::new();
    let forgotten = f.store.sweep(|| panic!("no folder to check"));
    assert_eq!(forgotten, 0);
}
