use super::*;
use std::process::Command;

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args([
            "-c",
            "user.name=MonoCode",
            "-c",
            "user.email=monocode@test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "MonoCode")
        .env("GIT_AUTHOR_EMAIL", "monocode@test")
        .env("GIT_COMMITTER_NAME", "MonoCode")
        .env("GIT_COMMITTER_EMAIL", "monocode@test")
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn init_git(dir: &Path, branch: &str) -> bool {
    git(dir, &["init"])
        && git(
            dir,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
        )
        && git(dir, &["config", "user.name", "MonoCode"])
        && git(dir, &["config", "user.email", "monocode@test"])
        && git(dir, &["config", "commit.gpgsign", "false"])
        && git(dir, &["config", "core.autocrlf", "false"])
}

fn init_git_commit(dir: &Path, files: &[(&str, &str)]) -> bool {
    if !init_git(dir, "main") {
        return false;
    }
    for (name, contents) in files {
        if std::fs::write(dir.join(name), contents).is_err() {
            return false;
        }
    }
    git(dir, &["add", "."]) && git(dir, &["commit", "-m", "init"])
}

fn init_bare(dir: &Path) -> bool {
    git(dir, &["init", "--bare"])
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    crate::util::git::git(dir).args(args).value()
}

fn git_run(dir: &Path, args: &[&str]) -> Option<String> {
    crate::util::git::git(dir).args(args).text()
}

fn index(dir: &Path) -> DiffIndex {
    diff_index(dir).unwrap()
}

fn file(dir: &Path, relative: &str) -> ChangedFile {
    index(dir)
        .files
        .into_iter()
        .find(|file| file.relative == relative)
        .unwrap()
}

#[test]
fn review_versions_invalidate_only_changed_file_sides() {
    let dir = tmp();
    let root = dir.path();
    assert!(init_git_commit(
        root,
        &[("a.txt", "base\n"), ("b.txt", "base\n")]
    ));
    std::fs::write(root.join("a.txt"), "stage\n").unwrap();
    assert!(git(root, &["add", "a.txt"]));
    std::fs::write(root.join("a.txt"), "work1\n").unwrap();
    std::fs::write(root.join("b.txt"), "other\n").unwrap();
    let first = diff_files(root).unwrap();
    let versions = file_diff_versions(root, &first).unwrap();
    assert_eq!(versions, file_diff_versions(root, &first).unwrap());

    std::fs::write(root.join("a.txt"), "work2\n").unwrap();
    let second = diff_files(root).unwrap();
    assert_eq!(first, second, "line counts cannot detect this edit");
    let edited = file_diff_versions(root, &second).unwrap();
    assert_ne!(versions["unstaged:a.txt"], edited["unstaged:a.txt"]);
    assert_eq!(versions["staged:a.txt"], edited["staged:a.txt"]);
    assert_eq!(versions["unstaged:b.txt"], edited["unstaged:b.txt"]);

    assert!(git(root, &["add", "a.txt"]));
    let staged = file_diff_versions(root, &second).unwrap();
    assert_ne!(edited["staged:a.txt"], staged["staged:a.txt"]);
    assert_ne!(edited["unstaged:a.txt"], staged["unstaged:a.txt"]);
    assert_eq!(edited["unstaged:b.txt"], staged["unstaged:b.txt"]);
}

#[test]
fn versions_come_from_the_changed_paths_not_the_whole_index() {
    use super::review::{index_listing, MAX_LISTED_PATHS};
    let dir = tmp();
    let root = dir.path();
    let tracked: Vec<(String, String)> = (0..30)
        .map(|n| (format!("f{n}.txt"), format!("base {n}\n")))
        .collect();
    let files: Vec<(&str, &str)> = tracked
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    assert!(init_git_commit(root, &files));
    std::fs::write(root.join("f3.txt"), "edit\n").unwrap();
    std::fs::write(root.join("new[1].txt"), "new\n").unwrap();
    let snapshot = diff_files(root).unwrap();
    assert_eq!(snapshot.files.len(), 2);

    let whole = {
        let mut padded = snapshot.clone();
        padded.files = (0..=MAX_LISTED_PATHS)
            .map(|_| snapshot.files[0].clone())
            .collect();
        index_listing(root, &padded).unwrap()
    };
    assert_eq!(whole.len(), 1);
    assert!(
        whole[0].contains("f29.txt"),
        "a crowded index is listed whole"
    );

    let listed = index_listing(root, &snapshot).unwrap();
    let text = listed.concat();
    assert!(text.contains("f3.txt"));
    assert!(
        !text.contains("f4.txt"),
        "files that did not change are not listed: {text:?}"
    );
    let versions = file_diff_versions(root, &snapshot).unwrap();
    assert!(versions.contains_key("unstaged:f3.txt"));
    assert!(versions.contains_key("unstaged:new[1].txt"));
}

#[test]
fn review_index_revalidates_closed_views_and_subdirectories() {
    let dir = tmp();
    let root = dir.path();
    std::fs::create_dir(root.join("src")).unwrap();
    assert!(init_git_commit(root, &[("src/a.txt", "base\n")]));
    std::fs::write(root.join("src/a.txt"), "edit\n").unwrap();
    let before = diff_files(root).unwrap();
    let added_name = if cfg!(windows) {
        " new file.txt"
    } else {
        " new\tfile.txt"
    };
    std::fs::write(root.join("src").join(added_name), "new\n").unwrap();
    let next = review_index(root, Some(&before)).unwrap();
    assert_eq!(next.files.len(), 2);
    assert_eq!(next.files[1].additions, before.files[0].additions);
    let sub = review_index(&root.join("src"), None).unwrap();
    assert_eq!(sub.files[0].relative, added_name);
    assert_eq!(sub.files[1].relative, "a.txt");
    let versions = file_diff_versions(&root.join("src"), &sub).unwrap();
    assert!(versions.contains_key(&format!("unstaged:{added_name}")));
    assert!(versions.contains_key("unstaged:a.txt"));
    std::fs::remove_file(root.join("src/a.txt")).unwrap();
    let deleted = review_index(root, None).unwrap();
    assert_eq!(deleted.files[1].status, "deleted");
    assert!(file_diff_versions(root, &deleted).is_ok());
}

#[test]
fn review_versions_support_repositories_with_only_untracked_files() {
    let dir = tmp();
    assert!(init_git(dir.path(), "main"));
    std::fs::write(dir.path().join("new.txt"), "new\n").unwrap();
    let snapshot = review_index(dir.path(), None).unwrap();
    assert!(file_diff_versions(dir.path(), &snapshot)
        .unwrap()
        .contains_key("unstaged:new.txt"));
}

#[test]
fn diff_stats_are_zero_outside_a_repo() {
    let dir = tmp();
    std::fs::write(dir.path().join("notes.txt"), "hello\n").unwrap();
    assert_eq!(diff_stats(dir.path()).unwrap(), DiffStats::default());
}

#[test]
fn diff_stats_count_unstaged_and_untracked() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\nbeta\ngamma\n")]));
    std::fs::write(dir.join("a.txt"), "alpha\ngamma\ndelta\n").unwrap();
    std::fs::write(dir.join("new.txt"), "hello\nworld\n").unwrap();
    std::fs::write(dir.join("ignored.txt"), "nope\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
    // a.txt: -beta +delta; new.txt: +2; .gitignore: +1 untracked
    assert_eq!(
        diff_stats(dir).unwrap(),
        DiffStats {
            files: 3,
            additions: 4,
            deletions: 1
        }
    );
}

#[test]
fn diff_stats_are_zero_when_clean() {
    let dir = tmp();
    assert!(init_git_commit(dir.path(), &[("a.txt", "alpha\n")]));
    assert_eq!(diff_stats(dir.path()).unwrap(), DiffStats::default());
}

#[test]
fn diff_index_lists_modified_and_untracked() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\nbeta\ngamma\n")]));
    std::fs::write(dir.join("a.txt"), "alpha\ngamma\ndelta\n").unwrap();
    std::fs::write(dir.join("new.txt"), "hello\nworld\n").unwrap();

    let index = index(dir);
    assert_eq!(index.branch.as_deref(), Some("main"));
    assert_eq!(index.files.len(), 2);
    assert_eq!((index.additions, index.deletions), (3, 1));
    let modified = &index.files[0];
    assert_eq!(modified.relative, "a.txt");
    assert_eq!(modified.status, "modified");
    assert_eq!((modified.additions, modified.deletions), (1, 1));
    assert_eq!(modified.path, path_to_js(&dir.join("a.txt")));
    let untracked = &index.files[1];
    assert_eq!(untracked.relative, "new.txt");
    assert_eq!(untracked.status, "untracked");
    assert_eq!((untracked.additions, untracked.deletions), (2, 0));
    assert!(untracked.unstaged && !untracked.staged);
}

#[test]
fn diff_index_reports_added_and_deleted() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[("a.txt", "alpha\n"), ("b.txt", "b\n")]
    ));
    std::fs::write(dir.join("added.txt"), "x\n").unwrap();
    stage_file(dir, "added.txt").unwrap();
    std::fs::remove_file(dir.join("b.txt")).unwrap();
    assert_eq!(file(dir, "added.txt").status, "added");
    assert_eq!(file(dir, "b.txt").status, "deleted");
}

#[test]
fn diff_index_keeps_literal_non_ascii_paths() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[("한글.md", "before\n"), ("my file.txt", "one\n")]
    ));
    assert!(git(dir, &["config", "core.quotePath", "true"]));
    std::fs::write(dir.join("한글.md"), "before\nafter\n").unwrap();
    std::fs::write(dir.join("my file.txt"), "one\ntwo\n").unwrap();

    let hangul = file(dir, "한글.md");
    assert_eq!(hangul.status, "modified");
    assert_eq!(hangul.additions, 1);
    assert!(hangul.unstaged);
    let spaced = file(dir, "my file.txt");
    assert_eq!(spaced.status, "modified");
    assert_eq!(spaced.additions, 1);
}

#[test]
fn diff_index_keeps_paths_relative_to_nested_workspace() {
    let dir = tmp();
    let dir = dir.path();
    let workspace = dir.join("sub");
    std::fs::create_dir_all(workspace.join("sub")).unwrap();
    assert!(init_git_commit(
        dir,
        &[("sub/file.txt", "original\n"), ("sub/second.txt", "old\n")],
    ));
    std::fs::write(workspace.join("file.txt"), "staged\n").unwrap();
    assert!(git(dir, &["add", "--", "sub/file.txt"]));
    std::fs::write(workspace.join("second.txt"), "unstaged\n").unwrap();
    // Without --relative this collides with the tracked sub/file.txt key.
    std::fs::write(workspace.join("sub/file.txt"), "untracked\n").unwrap();

    let changes = index(&workspace);
    assert_eq!(changes.files.len(), 3);
    for (relative, staged, unstaged) in [
        ("file.txt", true, false),
        ("second.txt", false, true),
        ("sub/file.txt", false, true),
    ] {
        let file = changes
            .files
            .iter()
            .find(|file| file.relative == relative)
            .unwrap();
        assert_eq!(file.path, path_to_js(&workspace.join(relative)));
        assert_eq!((file.staged, file.unstaged), (staged, unstaged));
    }
}

#[test]
fn diff_index_works_without_a_head() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git(dir, "main"));
    std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(dir.join("b.txt"), "x\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    let index = index(dir);
    assert_eq!(index.head, None);
    assert_eq!(index.branch.as_deref(), Some("main"));
    let a = &index.files[0];
    assert_eq!((a.relative.as_str(), a.status.as_str()), ("a.txt", "added"));
    assert_eq!(a.additions, 2);
    assert!(a.staged && !a.unstaged);
    assert_eq!(index.files[1].status, "untracked");
}

#[test]
fn parse_decorations_classifies_head_local_remote_and_tags() {
    let remotes = vec!["origin".to_string()];
    let (head, refs) = parse_decorations(
        "HEAD -> main, origin/main, origin/HEAD, tag: v0.1.30, fix/foo",
        Some("abc"),
        "abc",
        &remotes,
    );
    assert!(head);
    let refs: Vec<_> = refs
        .iter()
        .map(|r| (r.name.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        refs,
        [
            ("main", "local"),
            ("origin/main", "remote"),
            ("v0.1.30", "tag"),
            ("fix/foo", "local"),
        ]
    );
    let (head, refs) = parse_decorations("HEAD", None, "abc", &remotes);
    assert!(head && refs.is_empty());
    assert!(!parse_decorations("", Some("def"), "abc", &remotes).0);
}

#[test]
fn parse_history_log_reads_records() {
    let text = "aaaa\0aa\0bbbb cccc\0Ann\x001700000000\0HEAD -> main\0Merge it\x1e\n\
                bbbb\0\0\0Bob\0bad\0\0\x1e\nshort\0record\x1e";
    let commits = parse_history_log(text, Some("aaaa"), &[]);
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].parents, ["bbbb", "cccc"]);
    assert_eq!(commits[0].timestamp, 1_700_000_000);
    assert_eq!(commits[0].subject, "Merge it");
    assert!(commits[0].head);
    assert_eq!(commits[1].short_sha, "bbbb");
    assert_eq!(commits[1].timestamp, 0);
    assert!(commits[1].parents.is_empty() && !commits[1].head);
}

#[test]
fn history_lists_commits_parents_and_head() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    assert!(git(dir, &["add", "."]));
    assert!(git(dir, &["commit", "-m", "second"]));

    let history = history(dir, Some(10)).unwrap();
    assert_eq!(history.commits.len(), 2);
    assert_eq!(
        history.head.as_deref(),
        Some(history.commits[0].sha.as_str())
    );
    assert_eq!(history.commits[0].subject, "second");
    assert_eq!(history.commits[1].subject, "init");
    assert_eq!(
        history.commits[0].parents,
        vec![history.commits[1].sha.clone()]
    );
    assert!(history.commits[0].head);
    assert!(!history.commits[1].head);
    assert_eq!(history.commits[0].author, "MonoCode");
    assert!(history.commits[0]
        .refs
        .iter()
        .any(|r| r.kind == "local" && r.name == "main"));
    assert_eq!(super::history(dir, Some(1)).unwrap().commits.len(), 1);
}

#[test]
fn history_empty_outside_a_repo() {
    let dir = tmp();
    assert_eq!(history(dir.path(), None).unwrap(), History::default());
}

#[test]
fn history_records_merge_parents() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    assert!(git(dir, &["checkout", "-b", "feature"]));
    std::fs::write(dir.join("feat.txt"), "one\n").unwrap();
    assert!(git(dir, &["add", "."]));
    assert!(git(dir, &["commit", "-m", "feature work"]));
    assert!(git(dir, &["checkout", "main"]));
    std::fs::write(dir.join("main.txt"), "two\n").unwrap();
    assert!(git(dir, &["add", "."]));
    assert!(git(dir, &["commit", "-m", "main work"]));
    assert!(git(
        dir,
        &["merge", "feature", "--no-ff", "-m", "Merge feature"]
    ));
    let history = history(dir, Some(20)).unwrap();
    let merge = history
        .commits
        .iter()
        .find(|commit| commit.subject == "Merge feature")
        .unwrap();
    assert_eq!(merge.parents.len(), 2);
}

#[test]
fn history_skips_stash_and_unmerged_branches() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    assert!(git(dir, &["checkout", "-b", "feature"]));
    std::fs::write(dir.join("feat.txt"), "one\n").unwrap();
    assert!(git(dir, &["add", "."]));
    assert!(git(dir, &["commit", "-m", "feature only"]));
    std::fs::write(dir.join("wip.txt"), "stash me\n").unwrap();
    assert!(git(dir, &["stash", "push", "-u", "-m", "wip stash"]));
    assert!(git(dir, &["checkout", "main"]));
    std::fs::write(dir.join("main.txt"), "two\n").unwrap();
    assert!(git(dir, &["add", "."]));
    assert!(git(dir, &["commit", "-m", "main only"]));

    let history = history(dir, Some(20)).unwrap();
    let subjects: Vec<&str> = history
        .commits
        .iter()
        .map(|commit| commit.subject.as_str())
        .collect();
    assert!(subjects.contains(&"main only"));
    assert!(subjects.contains(&"init"));
    assert!(!subjects.iter().any(|s| s.contains("feature only")));
    assert!(!subjects
        .iter()
        .any(|s| s.contains("wip stash") || s.contains("WIP on")));
}

#[test]
fn stage_and_unstage_file() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    let staged = file(dir, "a.txt");
    assert!(staged.staged && !staged.unstaged);
    unstage_file(dir, "a.txt").unwrap();
    let unstaged = file(dir, "a.txt");
    assert!(!unstaged.staged && unstaged.unstaged);
}

#[test]
fn stage_and_unstage_directory() {
    let dir = tmp();
    let dir = dir.path();
    std::fs::create_dir_all(dir.join("src/nested")).unwrap();
    std::fs::create_dir_all(dir.join("src-other")).unwrap();
    assert!(init_git_commit(
        dir,
        &[
            ("src/app.ts", "before\n"),
            ("src/nested/deleted.ts", "delete me\n"),
            ("src-other/app.ts", "before\n"),
            ("ready.txt", "before\n"),
            (".gitignore", "src/ignored.txt\n"),
        ],
    ));
    std::fs::write(dir.join("src/app.ts"), "after\n").unwrap();
    std::fs::remove_dir_all(dir.join("src/nested")).unwrap();
    std::fs::create_dir_all(dir.join("src/added")).unwrap();
    std::fs::write(dir.join("src/added/new.ts"), "new\n").unwrap();
    std::fs::write(dir.join("src/ignored.txt"), "ignored\n").unwrap();
    std::fs::write(dir.join("src-other/app.ts"), "outside\n").unwrap();
    std::fs::write(dir.join("ready.txt"), "ready\n").unwrap();
    stage_file(dir, "ready.txt").unwrap();

    stage_file(dir, "src").unwrap();
    let staged = index(dir);
    assert_eq!(staged.files.len(), 5);
    for file in &staged.files {
        let in_folder = file.relative.starts_with("src/");
        assert_eq!(file.staged, in_folder || file.relative == "ready.txt");
        assert_eq!(file.unstaged, file.relative == "src-other/app.ts");
    }

    unstage_file(dir, "src").unwrap();
    let unstaged = index(dir);
    assert_eq!(unstaged.files.len(), 5);
    for file in &unstaged.files {
        assert_eq!(file.staged, file.relative == "ready.txt");
        assert_eq!(file.unstaged, file.relative != "ready.txt");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("src/app.ts")).unwrap(),
        "after\n"
    );
}

#[cfg(unix)]
#[test]
fn stage_and_unstage_literal_directory_names() {
    for folder in ["*", "folder?", "[ab]", ":(glob)*"] {
        let dir = tmp();
        let dir = dir.path();
        for directory in [folder, "a", "folderx"] {
            std::fs::create_dir(dir.join(directory)).unwrap();
        }
        let inside = format!("{folder}/inside.txt");
        let tracked = [
            inside.as_str(),
            "a/other.txt",
            "folderx/other.txt",
            "ready.txt",
        ];
        let initial: Vec<_> = tracked.iter().map(|path| (*path, "before\n")).collect();
        assert!(init_git_commit(dir, &initial));
        for path in tracked {
            std::fs::write(dir.join(path), "after\n").unwrap();
        }
        let staged_paths = || {
            git_run(dir, &["diff", "--cached", "--name-only", "-z"])
                .unwrap()
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        stage_file(dir, "ready.txt").unwrap();
        stage_file(dir, folder).unwrap();
        let mut expected = vec![inside.clone(), "ready.txt".to_string()];
        expected.sort();
        assert_eq!(staged_paths(), expected, "stage folder {folder}");
        unstage_file(dir, folder).unwrap();
        assert_eq!(staged_paths(), vec!["ready.txt"], "unstage folder {folder}");
    }
}

#[test]
fn stage_all_and_unstage_all() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[("a.txt", "alpha\n"), ("b.txt", "b\n")]
    ));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    std::fs::remove_file(dir.join("b.txt")).unwrap();
    std::fs::write(dir.join("new.txt"), "hello\n").unwrap();
    stage_all(dir).unwrap();
    assert!(index(dir).files.iter().all(|f| f.staged && !f.unstaged));
    assert_eq!(file(dir, "new.txt").status, "added");
    unstage_all(dir).unwrap();
    assert!(index(dir).files.iter().all(|f| !f.staged && f.unstaged));
    assert_eq!(file(dir, "new.txt").status, "untracked");
}

#[test]
fn discard_restores_tracked_and_deletes_untracked() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    std::fs::write(dir.join("new.txt"), "hello\n").unwrap();
    std::fs::create_dir(dir.join("newdir")).unwrap();
    std::fs::write(dir.join("newdir/x.txt"), "x\n").unwrap();
    discard_file(dir, "a.txt").unwrap();
    discard_file(dir, "new.txt").unwrap();
    discard_file(dir, "newdir").unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "alpha\n"
    );
    assert!(!dir.join("new.txt").exists());
    assert!(!dir.join("newdir/x.txt").exists());
    assert!(index(dir).files.is_empty());
}

#[test]
fn discard_all_restores_unstaged_and_keeps_staged() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[("a.txt", "alpha\n"), ("b.txt", "one\n")]
    ));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    std::fs::write(dir.join("b.txt"), "two\n").unwrap();
    stage_file(dir, "b.txt").unwrap();
    std::fs::write(dir.join("b.txt"), "three\n").unwrap();
    std::fs::write(dir.join("new.txt"), "hello\n").unwrap();
    discard_all(dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "alpha\n"
    );
    assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "two\n");
    assert!(!dir.join("new.txt").exists());
    let b = file(dir, "b.txt");
    assert!(b.staged && !b.unstaged);
    assert!(index(dir).files.iter().all(|file| !file.unstaged));
}

#[test]
fn discard_keeps_staged_hunks() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    std::fs::write(dir.join("a.txt"), "gamma\n").unwrap();
    discard_file(dir, "a.txt").unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "beta\n"
    );
    let a = file(dir, "a.txt");
    assert!(a.staged && !a.unstaged);
}

#[test]
fn stage_rejects_path_escape() {
    let dir = tmp();
    for path in ["../secret.txt", "/etc/passwd", "", "a//b"] {
        assert_eq!(stage_file(dir.path(), path).unwrap_err(), "Invalid path");
        assert!(unstage_file(dir.path(), path).is_err());
        assert!(discard_file(dir.path(), path).is_err());
    }
}

#[test]
fn commit_clears_staged_files() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    commit(dir, "update a", false).unwrap();
    let index = index(dir);
    assert!(index.files.is_empty());
    assert_eq!(index.head, git_stdout(dir, &["rev-parse", "HEAD"]));
    assert_eq!(head_message(dir).unwrap(), "update a");
}

#[test]
fn commit_rejects_empty_message() {
    let dir = tmp();
    assert_eq!(
        commit(dir.path(), "   ", false).unwrap_err(),
        "Commit message cannot be empty"
    );
}

#[test]
fn commit_amend_rewrites_head_with_staged_changes() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    commit(dir, "amended", true).unwrap();
    assert!(index(dir).files.is_empty());
    assert_eq!(
        git_stdout(dir, &["rev-list", "--count", "HEAD"]).as_deref(),
        Some("1")
    );
    assert_eq!(head_message(dir).unwrap(), "amended");
    assert_eq!(
        git_stdout(dir, &["show", "HEAD:a.txt"]).as_deref(),
        Some("beta")
    );
}

#[test]
fn head_message_returns_subject_and_body() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    commit(dir, "Subject line\n\nBody text", false).unwrap();
    assert_eq!(head_message(dir).unwrap(), "Subject line\n\nBody text");
}

#[test]
fn head_message_fails_without_commits() {
    let dir = tmp();
    assert!(init_git(dir.path(), "main"));
    assert_eq!(head_message(dir.path()).unwrap_err(), "No commits yet");
}

#[test]
fn signing_hint_ignores_other_errors() {
    let error = "nothing to commit, working tree clean".to_string();
    assert_eq!(with_signing_hint(error.clone()), error);
}

#[test]
fn commit_reports_signing_failure_with_hint() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "a\n")]));
    std::fs::write(dir.join("a.txt"), "b\n").unwrap();
    for args in [
        ["config", "commit.gpgsign", "true"],
        ["config", "gpg.format", "openpgp"],
        ["config", "gpg.program", "/nonexistent/monocode-gpg"],
    ] {
        assert!(git(dir, &args));
    }
    assert!(git(dir, &["add", "."]));
    let error = commit(dir, "signed", false).unwrap_err();
    assert!(error.contains("Git couldn't sign this commit"), "{error}");
}

#[test]
fn staged_context_reads_cached_diff() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    std::fs::write(dir.join("a.txt"), "beta\n").unwrap();
    stage_file(dir, "a.txt").unwrap();
    let context = staged_context(dir).unwrap();
    assert_eq!(context.branch.as_deref(), Some("main"));
    assert!(context.summary.contains("a.txt"));
    assert!(context.patch.contains("beta"));
}

#[test]
fn staged_context_falls_back_to_unstaged_and_untracked() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "alpha\n")]));
    assert_eq!(staged_context(dir).unwrap_err(), "No changes to summarize");
    std::fs::write(dir.join("a.txt"), "gamma\n").unwrap();
    std::fs::write(dir.join("new.txt"), "n\n").unwrap();
    let context = staged_context(dir).unwrap();
    assert!(context.patch.contains("gamma"));
    assert!(context.summary.ends_with("\nUntracked files:\nnew.txt"));
}

fn with_origin(repo: &Path, origin: &Path) {
    assert!(init_bare(origin));
    let url = origin.to_string_lossy().into_owned();
    assert!(git(repo, &["remote", "add", "origin", &url]));
    assert!(git(repo, &["push", "-u", "origin", "main"]));
}

#[test]
fn sync_counts_unpushed_commits() {
    let (repo, origin) = (tmp(), tmp());
    let repo = repo.path();
    assert!(init_git_commit(repo, &[("a.txt", "alpha\n")]));
    with_origin(repo, origin.path());
    std::fs::write(repo.join("a.txt"), "beta\n").unwrap();
    stage_file(repo, "a.txt").unwrap();
    commit(repo, "second", false).unwrap();
    let index = index(repo);
    assert_eq!(index.remote.as_deref(), Some("origin"));
    assert_eq!(index.upstream.as_deref(), Some("origin/main"));
    assert_eq!(index.default_branch.as_deref(), Some("main"));
    assert_eq!(
        (index.ahead, index.behind, index.ahead_of_default),
        (1, 0, 1)
    );
    assert!(!index.head_pushed);
    push(repo).unwrap();
    let index = super::diff_index(repo).unwrap();
    assert_eq!(index.ahead, 0);
    assert!(index.head_pushed);
}

#[test]
fn feature_branch_without_upstream_counts_and_ranges() {
    let (repo, origin) = (tmp(), tmp());
    let repo = repo.path();
    assert!(init_git_commit(repo, &[("a.txt", "alpha\n")]));
    with_origin(repo, origin.path());
    assert!(git(repo, &["checkout", "-b", "feature"]));
    assert_eq!(
        range_context(repo).unwrap_err(),
        "No commits to include in a pull request"
    );
    std::fs::write(repo.join("a.txt"), "beta\n").unwrap();
    stage_file(repo, "a.txt").unwrap();
    commit(repo, "feature work", false).unwrap();
    let index = index(repo);
    assert_eq!(index.branch.as_deref(), Some("feature"));
    assert_eq!(index.upstream, None);
    assert_eq!((index.ahead, index.ahead_of_default), (1, 1));
    let range = range_context(repo).unwrap();
    assert_eq!(range.base, "main");
    assert_eq!(range.head, "feature");
    assert!(range.commit_summary.contains("feature work"));
    assert!(range.diff_patch.contains("+beta"));
    // First push sets the upstream.
    push(repo).unwrap();
    assert_eq!(
        super::diff_index(repo).unwrap().upstream.as_deref(),
        Some("origin/feature")
    );
}

#[test]
fn push_without_remote_errors() {
    let dir = tmp();
    assert!(init_git_commit(dir.path(), &[("a.txt", "a\n")]));
    assert_eq!(push(dir.path()).unwrap_err(), "No git remote to push to");
}

#[test]
fn sync_pulls_then_pushes() {
    let (origin, a, b) = (tmp(), tmp(), tmp());
    let (a, b): (PathBuf, PathBuf) = (a.path().into(), b.path().into());
    assert!(init_git_commit(&a, &[("a.txt", "alpha\n")]));
    with_origin(&a, origin.path());
    let url = origin.path().to_string_lossy().into_owned();
    assert!(git(
        origin.path(),
        &["symbolic-ref", "HEAD", "refs/heads/main"]
    ));
    assert!(git(
        &b,
        &[
            "clone",
            "-c",
            "core.autocrlf=false",
            "-b",
            "main",
            &url,
            "."
        ]
    ));
    for args in [
        ["config", "user.name", "MonoCode"],
        ["config", "user.email", "monocode@test"],
        ["config", "commit.gpgsign", "false"],
    ] {
        assert!(git(&b, &args));
    }

    std::fs::write(a.join("a.txt"), "beta\n").unwrap();
    stage_file(&a, "a.txt").unwrap();
    commit(&a, "from-a", false).unwrap();
    sync(&a).unwrap();
    pull(&b).unwrap();
    assert_eq!(std::fs::read_to_string(b.join("a.txt")).unwrap(), "beta\n");
    assert_eq!((index(&b).ahead, index(&b).behind), (0, 0));

    std::fs::write(b.join("b.txt"), "from-b\n").unwrap();
    stage_file(&b, "b.txt").unwrap();
    commit(&b, "from-b", false).unwrap();
    std::fs::write(a.join("c.txt"), "from-a-again\n").unwrap();
    stage_file(&a, "c.txt").unwrap();
    commit(&a, "from-a-again", false).unwrap();
    sync(&a).unwrap();
    sync(&b).unwrap();
    assert!(b.join("c.txt").exists());
    sync(&a).unwrap();
    assert!(a.join("b.txt").exists());
}

#[test]
fn parse_gh_pr_list_prefers_open() {
    let json = r#"[{"number":2,"title":"Old","url":"https://example.com/2","state":"MERGED"},{"number":3,"title":"Now","url":"https://example.com/3","state":"OPEN"}]"#;
    let pr = parse_gh_pr_list(json).unwrap();
    assert_eq!(pr.number, 3);
    assert_eq!(pr.state, "open");
    let pr = parse_gh_pr_list(
        r#"[{"number":2,"title":"Old","url":"u","state":"MERGED"},{"number":1,"title":"Older","url":"u","state":"CLOSED"}]"#,
    )
    .unwrap();
    assert_eq!((pr.number, pr.state.as_str()), (2, "merged"));
    assert_eq!(parse_gh_pr_list("[]"), None);
}

#[test]
fn github_work_items_merge_issues_and_prs_newest_first() {
    let value = json!({"data": {"repository": {
        "pullRequests": {"nodes": [
            {"__typename": "PullRequest", "number": 7, "title": "Draft", "state": "OPEN",
             "isDraft": true, "updatedAt": "2026-10-02T00:00:00Z"},
            {"__typename": "PullRequest", "number": 5, "title": "Done", "state": "MERGED",
             "isDraft": false, "updatedAt": "2026-09-01T00:00:00Z"}
        ]},
        "issues": {"nodes": [
            {"__typename": "Issue", "number": 9, "title": "Bug", "state": "OPEN",
             "updatedAt": "2026-10-03T00:00:00Z"}
        ]}
    }}});
    let items = parse_github_work_items(&value, "acme/app");
    let summary: Vec<_> = items
        .iter()
        .map(|i| (i.item.kind.as_str(), i.item.number, i.state.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("issue", 9, "open"),
            ("pr", 7, "draft"),
            ("pr", 5, "merged")
        ]
    );
    assert_eq!(items[1].item.url, "https://github.com/acme/app/pull/7");
    assert_eq!(items[0].item.url, "https://github.com/acme/app/issues/9");

    let single = json!({"data": {"repository": {"issueOrPullRequest":
        {"__typename": "Issue", "number": 3, "title": "One", "state": "CLOSED"}}}});
    assert_eq!(
        parse_github_work_items(&single, "acme/app")[0].state,
        "closed"
    );
    let missing = json!({"data": {"repository": {"issueOrPullRequest": null}}});
    assert!(parse_github_work_items(&missing, "acme/app").is_empty());
}

#[test]
fn pr_head_filter_qualifies_branch_with_repo_owner() {
    assert_eq!(
        github_pr_head_filter("acme/widget", "feature/x").as_deref(),
        Some("acme:feature/x")
    );
    assert_eq!(github_pr_head_filter("bad", "feature"), None);
}

#[test]
fn split_github_repo_reads_owner_and_name() {
    assert_eq!(
        split_github_repo(" acme/widget ").unwrap(),
        ("acme".into(), "widget".into())
    );
    assert!(split_github_repo("acme").is_err());
    assert!(split_github_repo("acme/a/b").is_err());
    assert!(split_github_repo("ac me/widget").is_err());
}

#[test]
fn pr_create_rejects_empty_title() {
    let dir = tmp();
    assert_eq!(
        pr_create(dir.path(), "  ", "", "main", "feature").unwrap_err(),
        "Pull request title cannot be empty"
    );
}

fn statuses(files: &[ChangedFile]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|file| (file.relative.clone(), file.status.clone()))
        .collect()
}

#[test]
fn changes_review_and_commits_read_status_the_same_way() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[("keep.txt", "one\n"), ("gone.txt", "bye\n")]
    ));
    std::fs::write(dir.join("keep.txt"), "two\n").unwrap();
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    std::fs::write(dir.join("new.txt"), "new\n").unwrap();
    stage_file(dir, "new.txt").unwrap();
    std::fs::write(dir.join("intent.txt"), "later\n").unwrap();
    assert!(git(dir, &["add", "-N", "intent.txt"]));
    let changes = statuses(&index(dir).files);
    assert_eq!(
        changes,
        [
            ("gone.txt".to_owned(), "deleted".to_owned()),
            ("intent.txt".into(), "added".into()),
            ("keep.txt".into(), "modified".into()),
            ("new.txt".into(), "added".into()),
        ]
    );
    assert_eq!(statuses(&review_index(dir, None).unwrap().files), changes);
    stage_all(dir).unwrap();
    commit(dir, "second", false).unwrap();
    let head = git_stdout(dir, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(statuses(&commit_files(dir, &head).unwrap()), changes);
}

#[test]
fn listing_changes_costs_two_git_runs_and_sync_reads_each_base_once() {
    let (repo, origin) = (tmp(), tmp());
    let repo = repo.path();
    assert!(init_git_commit(
        repo,
        &[("a.txt", "alpha\n"), ("b.txt", "beta\n")]
    ));
    with_origin(repo, origin.path());
    std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
    std::fs::write(repo.join("b.txt"), "staged\n").unwrap();
    stage_file(repo, "b.txt").unwrap();
    std::fs::write(repo.join("c.txt"), "new\n").unwrap();

    let before = crate::util::run::spawned();
    let listed = diff_files(repo).unwrap();
    assert_eq!(crate::util::run::spawned() - before, 2);
    assert_eq!(listed.files.len(), 3);

    let before = crate::util::run::spawned();
    let index = index(repo);
    let used = crate::util::run::spawned() - before;
    assert!(used <= 8, "{used} git runs");
    assert_eq!(index.files, listed.files);
    assert_eq!(index.upstream.as_deref(), Some("origin/main"));
}

#[test]
fn a_refresh_reads_the_upstream_again_only_when_refs_or_head_moved() {
    let (repo, origin) = (tmp(), tmp());
    let repo = repo.path();
    assert!(init_git_commit(repo, &[("a.txt", "alpha\n")]));
    with_origin(repo, origin.path());
    let first = refresh_index(repo, None, false).unwrap();
    assert_eq!(first.upstream.as_deref(), Some("origin/main"));
    assert!(first.head_pushed);

    std::fs::write(repo.join("a.txt"), "edited\n").unwrap();
    let before = crate::util::run::spawned();
    let edited = refresh_index(repo, Some(&first), false).unwrap();
    assert_eq!(
        crate::util::run::spawned() - before,
        2,
        "a worktree edit runs no remote, upstream or ahead/behind read"
    );
    assert_eq!(edited.files.len(), 1);
    assert_eq!(
        (edited.upstream.as_deref(), edited.head_pushed),
        (Some("origin/main"), true),
        "the last upstream reading is kept"
    );

    let before = crate::util::run::spawned();
    let moved = refresh_index(repo, Some(&edited), true).unwrap();
    assert!(
        crate::util::run::spawned() - before > 2,
        "a ref change reads them"
    );
    assert_eq!(moved.upstream.as_deref(), Some("origin/main"));

    stage_file(repo, "a.txt").unwrap();
    commit(repo, "second", false).unwrap();
    let committed = refresh_index(repo, Some(&moved), false).unwrap();
    assert_eq!(
        (
            committed.ahead,
            committed.ahead_of_default,
            committed.head_pushed
        ),
        (1, 1, false),
        "a new HEAD reads where it stands, whatever the caller saw"
    );
    push(repo).unwrap();
    let pushed = refresh_index(repo, Some(&committed), true).unwrap();
    assert_eq!((pushed.ahead, pushed.head_pushed), (0, true));
}

#[test]
fn discard_all_restores_every_tracked_file_in_one_git_run() {
    let dir = tmp();
    let dir = dir.path();
    let names: Vec<String> = (0..20).map(|n| format!("f{n}.txt")).collect();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "base\n")).collect();
    assert!(init_git_commit(dir, &files));
    for name in &names {
        std::fs::write(dir.join(name), "edited\n").unwrap();
    }
    std::fs::write(dir.join("untracked.txt"), "new\n").unwrap();
    let before = crate::util::run::spawned();
    discard_all(dir).unwrap();
    let used = crate::util::run::spawned() - before;
    assert!(used <= 2, "{used} git runs");
    for name in &names {
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "base\n");
    }
    assert!(!dir.join("untracked.txt").exists());
    assert!(index(dir).files.is_empty());
}

#[test]
fn discard_takes_file_names_literally() {
    let dir = tmp();
    let dir = dir.path();
    let names = [
        "app/[id]/page.tsx",
        "app/i/page.tsx",
        "app/d/page.tsx",
        "notes?.md",
        "notes1.md",
        ":name",
        "name",
        "-x",
    ];
    std::fs::create_dir_all(dir.join("app/[id]")).unwrap();
    std::fs::create_dir_all(dir.join("app/i")).unwrap();
    std::fs::create_dir_all(dir.join("app/d")).unwrap();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (*name, "base\n")).collect();
    assert!(init_git_commit(dir, &files));
    for name in names {
        std::fs::write(dir.join(name), "edited\n").unwrap();
    }
    for name in ["app/[id]/page.tsx", "notes?.md", ":name", "-x"] {
        discard_file(dir, name).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "base\n");
    }
    for name in ["app/i/page.tsx", "app/d/page.tsx", "notes1.md", "name"] {
        assert_eq!(
            std::fs::read_to_string(dir.join(name)).unwrap(),
            "edited\n",
            "{name} was not selected"
        );
    }
}

#[test]
fn paths_keep_their_spaces_and_arrows() {
    let dir = tmp();
    let dir = dir.path();
    let names = ["notes.md ", " lead.txt", "a => b.txt", "notes.md", "b.txt"];
    let files: Vec<(&str, &str)> = names.iter().map(|name| (*name, "base\n")).collect();
    assert!(init_git_commit(dir, &files));
    for name in ["notes.md ", " lead.txt", "a => b.txt"] {
        std::fs::write(dir.join(name), "edited\n").unwrap();
    }
    assert_eq!(
        statuses(&index(dir).files),
        [
            (" lead.txt".to_owned(), "modified".to_owned()),
            ("a => b.txt".into(), "modified".into()),
            ("notes.md ".into(), "modified".into()),
        ]
    );
    stage_file(dir, "a => b.txt").unwrap();
    stage_file(dir, "notes.md ").unwrap();
    let staged: Vec<String> = index(dir)
        .files
        .into_iter()
        .filter(|file| file.staged)
        .map(|file| file.relative)
        .collect();
    assert_eq!(staged, ["a => b.txt", "notes.md "]);
    let diff = file_diff(dir, " lead.txt", false).unwrap();
    assert_eq!(
        (diff.original.as_ref(), diff.current.as_ref()),
        ("base\n", "edited\n")
    );
}

#[test]
fn a_staged_rename_counts_as_the_deletion_and_addition_it_lists() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("old.txt", "one\ntwo\nthree\n")]));
    assert!(git(dir, &["mv", "old.txt", "new.txt"]));
    let listed: Vec<_> = index(dir)
        .files
        .into_iter()
        .map(|file| (file.relative, file.status, file.additions, file.deletions))
        .collect();
    assert_eq!(
        listed,
        [
            ("new.txt".to_owned(), "added".to_owned(), 3, 0),
            ("old.txt".into(), "deleted".into(), 0, 3),
        ]
    );
    assert_eq!(
        diff_stats(dir).unwrap(),
        DiffStats {
            files: 2,
            additions: 3,
            deletions: 3,
        }
    );
}

#[cfg(unix)]
#[test]
fn untracked_line_counts_are_read_once_per_file_version() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git(dir, "main"));
    let notes = dir.join("notes.txt");
    std::fs::write(&notes, "a\nb\n").unwrap();
    assert_eq!(file(dir, "notes.txt").additions, 2);
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unread = file(dir, "notes.txt").additions;
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(unread, 2, "counted without reading the file again");
    std::fs::write(&notes, "a\nb\nc\n").unwrap();
    assert_eq!(file(dir, "notes.txt").additions, 3);
}

#[test]
fn one_listing_reads_a_bounded_amount_of_untracked_text() {
    let dir = tmp();
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    std::fs::write(&a, "1234\n6789\n").unwrap();
    std::fs::write(&b, "1234\n6789\n").unwrap();
    let mut listing = LineCounter {
        budget: 15,
        files: 10,
    };
    assert_eq!(listing.count(&a), 2);
    assert_eq!(listing.count(&b), 0, "past this listing's budget");
    let mut next = LineCounter {
        budget: 15,
        files: 10,
    };
    assert_eq!(next.count(&b), 2);
    let mut spent = LineCounter {
        budget: 0,
        files: 0,
    };
    assert_eq!(spent.count(&a), 2, "already counted");
}

#[test]
fn one_listing_opens_a_bounded_number_of_untracked_files() {
    let dir = tmp();
    let names: Vec<PathBuf> = (0..3)
        .map(|n| dir.path().join(format!("{n}.txt")))
        .collect();
    for name in &names {
        std::fs::write(name, "x\n").unwrap();
    }
    let mut listing = LineCounter {
        budget: u64::MAX,
        files: 2,
    };
    let counted: Vec<i64> = names.iter().map(|name| listing.count(name)).collect();
    assert_eq!(counted, [1, 1, 0], "past this listing's file budget");
    let mut next = LineCounter {
        budget: u64::MAX,
        files: 2,
    };
    assert_eq!(next.count(&names[2]), 1);
}

#[test]
fn file_diff_reads_each_side_and_flags_binary() {
    let dir = tmp();
    assert!(init_git_commit(
        dir.path(),
        &[("a.txt", "one\ntwo\n"), ("gone.txt", "x\n")]
    ));
    std::fs::write(dir.path().join("a.txt"), "one\nTWO\n").unwrap();
    std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
    std::fs::write(dir.path().join("new.txt"), "fresh\n").unwrap();
    std::fs::write(dir.path().join("bin.dat"), [0u8, 1, 2]).unwrap();
    let unstaged = file_diff(dir.path(), "a.txt", false).unwrap();
    assert_eq!(
        (unstaged.original.as_ref(), unstaged.current.as_ref()),
        ("one\ntwo\n", "one\nTWO\n")
    );
    assert_eq!(unstaged.status, "modified");
    assert_eq!(
        file_diff(dir.path(), "gone.txt", false).unwrap().status,
        "deleted"
    );
    let fresh = file_diff(dir.path(), "new.txt", false).unwrap();
    assert_eq!(
        (fresh.status.as_str(), fresh.original.as_ref()),
        ("untracked", "")
    );
    assert!(file_diff(dir.path(), "bin.dat", false).unwrap().binary);
    assert!(file_diff(dir.path(), "../escape", false).is_err());

    assert!(git(dir.path(), &["add", "a.txt"]));
    std::fs::write(dir.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();
    let staged = file_diff(dir.path(), "a.txt", true).unwrap();
    assert_eq!(
        (staged.original.as_ref(), staged.current.as_ref()),
        ("one\ntwo\n", "one\nTWO\n")
    );
    assert_eq!(
        file_diff(dir.path(), "a.txt", false)
            .unwrap()
            .original
            .as_ref(),
        "one\nTWO\n"
    );
}

#[test]
fn a_file_diff_keeps_its_wire_format() {
    let wire = r#"{"path":"/r/a.txt","relative":"a.txt","status":"modified","original":"one\r\n","current":"","binary":false,"tooLarge":true}"#;
    let diff: FileDiff = serde_json::from_str(wire).unwrap();
    assert_eq!(
        (
            diff.original.as_ref(),
            diff.current.as_ref(),
            diff.too_large
        ),
        ("one\r\n", "", true)
    );
    assert_eq!(serde_json::to_string(&diff).unwrap(), wire);
}

#[test]
fn stage_contents_stages_a_partial_file_only() {
    let dir = tmp();
    assert!(init_git_commit(dir.path(), &[("a.txt", "one\ntwo\n")]));
    std::fs::write(dir.path().join("a.txt"), "ONE\nTWO\n").unwrap();
    stage_contents(dir.path(), "a.txt", b"ONE\ntwo\n").unwrap();
    assert_eq!(
        file_diff(dir.path(), "a.txt", true)
            .unwrap()
            .current
            .as_ref(),
        "ONE\ntwo\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "ONE\nTWO\n"
    );
    let file = file(dir.path(), "a.txt");
    assert!(file.staged && file.unstaged);
}

#[test]
fn commit_files_and_diffs_include_the_root_commit() {
    let dir = tmp();
    assert!(init_git_commit(dir.path(), &[("a.txt", "one\n")]));
    let root = git_stdout(dir.path(), &["rev-parse", "HEAD"]).unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "bee\n").unwrap();
    assert!(git(dir.path(), &["add", "."]) && git(dir.path(), &["commit", "-m", "second"]));
    let head = git_stdout(dir.path(), &["rev-parse", "HEAD"]).unwrap();
    let files = commit_files(dir.path(), &head).unwrap();
    let summary: Vec<_> = files
        .iter()
        .map(|f| {
            (
                f.relative.as_str(),
                f.status.as_str(),
                f.additions,
                f.deletions,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [("a.txt", "modified", 1, 0), ("b.txt", "added", 1, 0)]
    );
    let diff = commit_file_diff(dir.path(), &head, "a.txt").unwrap();
    assert_eq!(
        (diff.original.as_ref(), diff.current.as_ref()),
        ("one\n", "one\ntwo\n")
    );
    let first = commit_file_diff(dir.path(), &root, "a.txt").unwrap();
    assert_eq!(
        (first.status.as_str(), first.original.as_ref()),
        ("added", "")
    );
    assert_eq!(commit_files(dir.path(), &root).unwrap().len(), 1);
    assert!(commit_files(dir.path(), "not-a-sha").is_err());
}

#[test]
fn commit_files_in_a_nested_workspace_stay_inside_it() {
    let dir = tmp();
    let dir = dir.path();
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    assert!(init_git_commit(
        dir,
        &[("app/src/a.rs", "one\n"), ("other.rs", "x\n")]
    ));
    std::fs::write(dir.join("app/src/a.rs"), "one\ntwo\n").unwrap();
    std::fs::write(dir.join("other.rs"), "y\n").unwrap();
    assert!(git(dir, &["commit", "-am", "both"]));
    let head = git_stdout(dir, &["rev-parse", "HEAD"]).unwrap();
    let workspace = dir.join("app");
    let files = commit_files(&workspace, &head).unwrap();
    let listed: Vec<_> = files
        .iter()
        .map(|file| (file.relative.as_str(), file.path.clone()))
        .collect();
    assert_eq!(
        listed,
        [("src/a.rs", path_to_js(&workspace.join("src/a.rs")))]
    );
    let diff = commit_file_diff(&workspace, &head, "src/a.rs").unwrap();
    assert_eq!(
        (diff.original.as_ref(), diff.current.as_ref()),
        ("one\n", "one\ntwo\n")
    );
}

#[test]
fn commit_file_status_comes_from_the_trees_not_from_emptiness() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("full.txt", "text\n")]));
    std::fs::write(dir.join("__init__.py"), "").unwrap();
    std::fs::write(dir.join("full.txt"), "").unwrap();
    assert!(git(dir, &["add", "."]) && git(dir, &["commit", "-m", "empty"]));
    let head = git_stdout(dir, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(
        commit_file_diff(dir, &head, "__init__.py").unwrap().status,
        "added"
    );
    assert_eq!(
        commit_file_diff(dir, &head, "full.txt").unwrap().status,
        "modified"
    );
}

#[cfg(unix)]
#[test]
fn a_tracked_symlink_diffs_as_its_target_path() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git(dir, "main"));
    std::fs::create_dir(dir.join("shared")).unwrap();
    std::fs::write(dir.join("shared/config"), "contents\n").unwrap();
    std::os::unix::fs::symlink("shared/config", dir.join("config")).unwrap();
    std::os::unix::fs::symlink("shared", dir.join("folder")).unwrap();
    assert!(git(dir, &["add", "."]) && git(dir, &["commit", "-m", "links"]));
    let link = file_diff(dir, "config", false).unwrap();
    assert_eq!(
        (
            link.original.as_ref(),
            link.current.as_ref(),
            link.status.as_str()
        ),
        ("shared/config", "shared/config", "modified")
    );
    let folder = file_diff(dir, "folder", false).unwrap();
    assert_eq!(
        (folder.current.as_ref(), folder.status.as_str()),
        ("shared", "modified")
    );
    std::fs::remove_file(dir.join("config")).unwrap();
    std::os::unix::fs::symlink("shared/other", dir.join("config")).unwrap();
    assert_eq!(
        file_diff(dir, "config", false).unwrap().current.as_ref(),
        "shared/other"
    );
}

#[test]
fn a_file_past_the_diff_limit_is_not_read() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "one\n")]));
    let limit = crate::util::limits::MAX_TEXT_FILE_BYTES as usize;
    let large = vec![b'x'; 2 * limit];
    std::fs::write(dir.join("big.log"), &large).unwrap();
    let before = review::read();
    let untracked = file_diff(dir, "big.log", false).unwrap();
    assert!(untracked.too_large && !untracked.binary);
    assert_eq!(untracked.status, "untracked");
    assert!(review::read() - before <= 8000);
    assert!(git(dir, &["add", "big.log"]));
    let before = review::read();
    let staged = file_diff(dir, "big.log", true).unwrap();
    assert!(staged.too_large);
    assert_eq!(staged.status, "added");
    assert!(review::read() - before <= limit);
    let mut binary = large;
    binary[10] = 0;
    std::fs::write(dir.join("big.log"), &binary).unwrap();
    let unstaged = file_diff(dir, "big.log", false).unwrap();
    assert!(unstaged.too_large && unstaged.binary);
}

#[test]
fn commit_prompts_read_no_more_of_a_patch_than_they_keep() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(dir, &[("a.txt", "one\n")]));
    let lock: String = (0..200_000).map(|i| format!("package-{i}\n")).collect();
    std::fs::write(dir.join("lock.txt"), &lock).unwrap();
    stage_file(dir, "lock.txt").unwrap();
    let context = staged_context(dir).unwrap();
    assert!(context.patch.len() <= text::bytes_for_units(text::PATCH_UNITS));
    let prompt = commit_message_prompt(context.branch.as_deref(), &context.summary, &context.patch);
    assert!(prompt.ends_with("\n\n[truncated]"));
    assert!(prompt.contains("+package-0\n"));
}

#[test]
fn a_diff_id_names_its_side_and_path() {
    assert_eq!(diff_id(true, "src/a.rs"), "staged:src/a.rs");
    assert_eq!(diff_id(false, "src/a.rs"), "unstaged:src/a.rs");
    for (staged, relative) in [(true, "a:b.rs"), (false, "dir/staged:x")] {
        let id = diff_id(staged, relative);
        assert_eq!(parse_diff_id(&id), Some((staged, relative)));
    }
    assert_eq!(parse_diff_id("a.rs"), None);
}

#[cfg(unix)]
#[test]
fn upstream_lookup_keeps_a_timeout_apart_from_a_missing_upstream() {
    let lookup = |script: &str, timeout: Duration| {
        upstream_from_output(
            crate::util::run::Run::new("/bin/sh")
                .args(["-c", script])
                .deadline(timeout)
                .run_blocking(),
        )
    };
    let limit = Duration::from_secs(5);
    assert_eq!(lookup("printf 'origin/main\\n'", limit), Ok(true));
    // Exit 128 with no stdout is how git reports a branch without an upstream.
    assert_eq!(lookup("exit 128", limit), Ok(false));
    assert!(lookup("exec sleep 10", Duration::from_millis(50)).is_err());
}

#[cfg(unix)]
#[test]
fn a_failing_clean_filter_errors_instead_of_returning_an_empty_or_partial_list() {
    let dir = tmp();
    let dir = dir.path();
    assert!(init_git_commit(
        dir,
        &[
            ("a.bin", "one\n"),
            (".gitattributes", "*.bin filter=broken\n")
        ],
    ));
    assert!(git(
        dir,
        &[
            "config",
            "filter.broken.clean",
            "echo filter boom >&2; exit 1"
        ]
    ));
    assert!(git(dir, &["config", "filter.broken.required", "true"]));
    std::fs::write(dir.join("a.bin"), "two\n").unwrap();
    std::fs::write(dir.join("untracked.txt"), "hello\n").unwrap();

    for (name, result) in [
        ("diff_index", diff_index(dir).map(|_| ())),
        ("diff_files", diff_files(dir).map(|_| ())),
        ("diff_stats", diff_stats(dir).map(|_| ())),
        ("discard_all", discard_all(dir)),
    ] {
        let err = result.expect_err(&format!("{name} must surface the clean filter error"));
        assert!(err.contains("filter boom"), "{name}: {err}");
    }
}
