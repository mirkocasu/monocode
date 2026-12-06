//! Exact native transcript copy, including Codex fork/subagent dependencies.
use super::Profile;
use crate::provider::Kind;
use std::path::{Path, PathBuf};
mod codex;
use codex::*;
pub(super) fn transfer(from: &Profile, to: &Profile, kind: Kind, id: &str) -> Result<(), String> {
    validate_thread_id(id)?;
    let copy = match kind {
        Kind::Claude => transfer_claude,
        Kind::Codex => transfer_codex,
        _ => return Err("Native transcript transfer is not supported for this provider".into()),
    };
    let from = if kind == Kind::Claude && from.id == super::DEFAULT {
        super::legacy_claude_config_dir(Some(id)).map_or_else(|| from.home(kind), Ok)?
    } else {
        from.home(kind)?
    };
    let to = to.home(kind)?;
    if same_path(&from, &to) {
        return Ok(());
    }
    copy(&from, &to, id)
}
fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Claude keeps `projects/<cwd>/<id>.jsonl`, with subagent transcripts and
/// large tool results in `projects/<cwd>/<id>/` and edit checkpoints in
/// `file-history/<id>/`. The transcript is copied last: it is what `--resume`
/// looks for, so a partial copy is never mistaken for a complete one.
fn transfer_claude(from: &Path, to: &Path, id: &str) -> Result<(), String> {
    let name = format!("{id}.jsonl");
    let project = std::fs::read_dir(from.join("projects"))
        .ok()
        .and_then(|projects| {
            projects
                .flatten()
                .map(|entry| entry.path())
                .find(|dir| dir.join(&name).is_file())
        })
        .ok_or("Could not find the Claude conversation to carry over")?;
    let dest_project = to.join("projects").join(
        project
            .file_name()
            .ok_or("Invalid Claude project directory")?,
    );
    std::fs::create_dir_all(&dest_project).map_err(|e| e.to_string())?;
    copy_tree(&project.join(id), &dest_project.join(id))?;
    copy_tree(
        &from.join("file-history").join(id),
        &to.join("file-history").join(id),
    )?;
    crate::util::fsx::copy_atomic(&project.join(&name), &dest_project.join(&name))
        .map_err(|e| format!("Could not carry the Claude conversation over: {e}"))
}

fn copy_tree(source: &Path, dest: &Path) -> Result<(), String> {
    let entries = match std::fs::read_dir(source) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let target = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            crate::util::fsx::copy_atomic(&entry.path(), &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Codex resolves a thread id to its rollout file. Spawned agents and forked
/// history live in their own rollouts, so those are carried along, and the
/// root is copied last for the same reason as Claude's transcript.
fn transfer_codex(from: &Path, to: &Path, id: &str) -> Result<(), String> {
    let rollouts = Rollouts::scan(&[from.join("sessions"), from.join("archived_sessions")])?;
    let root = rollouts
        .find(id)
        .ok_or("Could not find the Codex conversation to carry over")?;
    let sqlite_home = std::env::var_os("CODEX_SQLITE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| from.to_path_buf());
    let agents = spawned_agents(&sqlite_home, id)?;

    let mut files = vec![root.to_path_buf()];
    let mut index = 0;
    let mut pending = agents.descendants;
    loop {
        while index < files.len() {
            // Compressed rollouts can retain a plain JSONL append tail.
            let path = files[index].clone();
            let sibling = if path.extension().is_some_and(|ext| ext == "zst") {
                path.with_extension("")
            } else {
                let mut compressed = path.as_os_str().to_os_string();
                compressed.push(".zst");
                PathBuf::from(compressed)
            };
            if sibling.is_file() && !files.contains(&sibling) {
                files.push(sibling);
            }
            if let Some(base) = history_base(&path)? {
                validate_thread_id(&base)?;
                pending.push(base);
            }
            index += 1;
        }
        let Some(thread) = pending.pop() else { break };
        if files.iter().any(|path| rollout_matches(path, &thread)) {
            continue;
        }
        // A spawned agent that never wrote a rollout has nothing to resume.
        if let Some(path) = rollouts.find(&thread) {
            files.push(path.to_path_buf());
        }
    }

    let edges_db = if agents.closed.is_empty() {
        None
    } else {
        Some(edges_destination(to)?)
    };
    for path in files.iter().rev() {
        let dest = rollout_dest(to, path)?;
        crate::util::fsx::copy_atomic(path, &dest)
            .map_err(|e| format!("Could not carry the Codex conversation over: {e}"))?;
    }
    // Closed agents are recorded only in SQLite. Without them, resuming would
    // treat finished subagents as still open.
    if let Some(db) = edges_db {
        apply_agent_edges(&db, agents.closed)?;
    }
    Ok(())
}

/// Every file under the rollout folders, listed once for all the lookups a
/// transfer makes.
struct Rollouts(Vec<(String, PathBuf)>);

impl Rollouts {
    fn scan(roots: &[PathBuf]) -> Result<Self, String> {
        let mut files = Vec::new();
        for root in roots.iter().filter(|root| root.is_dir()) {
            list_files(root, &mut files)?;
        }
        Ok(Self(files))
    }

    /// The first rollout of `thread`, in the order Codex's folders list them.
    fn find(&self, thread: &str) -> Option<&Path> {
        let (plain, compressed) = (format!("-{thread}.jsonl"), format!("-{thread}.jsonl.zst"));
        self.0
            .iter()
            .find(|(name, _)| name.ends_with(&plain) || name.ends_with(&compressed))
            .map(|(_, path)| path.as_path())
    }
}

fn list_files(dir: &Path, files: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_file() {
            files.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        } else if kind.is_dir() {
            list_files(&entry.path(), files)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(tempfile::TempDir);
    impl Fixture {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        fn from(&self) -> PathBuf {
            self.0.path().join("from")
        }
        fn to(&self) -> PathBuf {
            self.0.path().join("to")
        }
    }

    #[test]
    fn carries_a_claude_transcript_with_its_subagents_and_checkpoints() {
        let fixture = Fixture::new();
        let project = fixture.from().join("projects").join("-Users-me-app");
        std::fs::create_dir_all(project.join("abc").join("subagents")).unwrap();
        std::fs::write(project.join("abc.jsonl"), "{\"turn\":2}\n").unwrap();
        std::fs::write(
            project.join("abc").join("subagents").join("agent-1.jsonl"),
            "x",
        )
        .unwrap();
        std::fs::create_dir_all(fixture.from().join("file-history").join("abc")).unwrap();
        std::fs::write(
            fixture.from().join("file-history").join("abc").join("v1"),
            "y",
        )
        .unwrap();
        std::fs::write(project.join("other.jsonl"), "unrelated").unwrap();
        // An older copy from an earlier switch is replaced by the newer one.
        let dest = fixture.to().join("projects").join("-Users-me-app");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("abc.jsonl"), "{\"turn\":1}\n").unwrap();

        transfer_claude(&fixture.from(), &fixture.to(), "abc").unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("abc.jsonl")).unwrap(),
            "{\"turn\":2}\n"
        );
        assert!(dest
            .join("abc")
            .join("subagents")
            .join("agent-1.jsonl")
            .is_file());
        assert!(fixture
            .to()
            .join("file-history")
            .join("abc")
            .join("v1")
            .is_file());
        assert!(!dest.join("other.jsonl").exists());
    }

    #[test]
    fn reports_a_missing_claude_transcript() {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture.from().join("projects")).unwrap();
        assert!(transfer_claude(&fixture.from(), &fixture.to(), "missing").is_err());
    }

    #[test]
    fn carries_a_codex_rollout_and_its_inherited_history() {
        let fixture = Fixture::new();
        let write = |dir: &str, id: &str, base: Option<&str>| {
            let dir = fixture.from().join(dir).join("2026").join("10").join("08");
            std::fs::create_dir_all(&dir).unwrap();
            let meta = serde_json::json!({"type":"session_meta","payload":{"id":id,"history_base":base.map(|id| serde_json::json!({"thread_id":id}))}});
            std::fs::write(
                dir.join(format!("rollout-2026-10-08T10-00-00-{id}.jsonl")),
                format!("{meta}\n"),
            )
            .unwrap();
        };
        write("sessions", "root-1", Some("base-1"));
        write("archived_sessions", "base-1", None);
        write("sessions", "unrelated-1", None);

        transfer_codex(&fixture.from(), &fixture.to(), "root-1").unwrap();

        let day = fixture
            .to()
            .join("sessions")
            .join("2026")
            .join("10")
            .join("08");
        assert!(day
            .join("rollout-2026-10-08T10-00-00-root-1.jsonl")
            .is_file());
        assert!(day
            .join("rollout-2026-10-08T10-00-00-base-1.jsonl")
            .is_file());
        assert!(!day
            .join("rollout-2026-10-08T10-00-00-unrelated-1.jsonl")
            .exists());
    }

    fn rollout(home: &Path, id: &str) {
        let dir = home.join("sessions/2026/10/08");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({"type":"session_meta","payload":{"id":id}});
        std::fs::write(
            dir.join(format!("rollout-2026-10-08T10-00-00-{id}.jsonl")),
            format!("{meta}\n"),
        )
        .unwrap();
    }

    fn edges_db(home: &Path) -> rusqlite::Connection {
        std::fs::create_dir_all(home).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE thread_spawn_edges(parent_thread_id TEXT NOT NULL, child_thread_id TEXT PRIMARY KEY, status TEXT NOT NULL)")
            .unwrap();
        db
    }

    #[test]
    fn carries_spawned_agents_and_their_closed_state() {
        let fixture = Fixture::new();
        for id in ["root-1", "child-1", "grandchild-1", "open-1"] {
            rollout(&fixture.from(), id);
        }
        edges_db(&fixture.from())
            .execute_batch("INSERT INTO thread_spawn_edges VALUES ('root-1','child-1','closed'),('child-1','grandchild-1','closed'),('root-1','open-1','open')")
            .unwrap();
        let destination = edges_db(&fixture.to());

        transfer_codex(&fixture.from(), &fixture.to(), "root-1").unwrap();

        let day = fixture.to().join("sessions/2026/10/08");
        for id in ["root-1", "child-1", "grandchild-1", "open-1"] {
            assert!(day
                .join(format!("rollout-2026-10-08T10-00-00-{id}.jsonl"))
                .is_file());
        }
        let mut closed: Vec<String> = destination
            .prepare("SELECT child_thread_id FROM thread_spawn_edges WHERE status = 'closed'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        closed.sort();
        assert_eq!(closed, ["child-1", "grandchild-1"]);
    }

    #[test]
    fn a_destination_that_cannot_record_closed_agents_is_left_untouched() {
        let fixture = Fixture::new();
        for id in ["root-1", "child-1"] {
            rollout(&fixture.from(), id);
        }
        edges_db(&fixture.from())
            .execute_batch("INSERT INTO thread_spawn_edges VALUES ('root-1','child-1','closed')")
            .unwrap();
        std::fs::create_dir_all(fixture.to()).unwrap();
        rusqlite::Connection::open(fixture.to().join("state_5.sqlite"))
            .unwrap()
            .execute_batch("CREATE TABLE threads(id TEXT)")
            .unwrap();

        assert!(transfer_codex(&fixture.from(), &fixture.to(), "root-1").is_err());
        assert!(!fixture.to().join("sessions").exists());
    }

    #[test]
    fn a_destination_without_a_state_database_refuses_closed_agents_and_is_left_untouched() {
        let fixture = Fixture::new();
        for id in ["root-1", "child-1"] {
            rollout(&fixture.from(), id);
        }
        edges_db(&fixture.from())
            .execute_batch("INSERT INTO thread_spawn_edges VALUES ('root-1','child-1','closed')")
            .unwrap();
        std::fs::create_dir_all(fixture.to()).unwrap();

        let error = transfer_codex(&fixture.from(), &fixture.to(), "root-1").unwrap_err();
        assert!(error.contains("Open Codex with it once"), "{error}");
        assert!(!fixture.to().join("sessions").exists());
    }

    #[test]
    fn a_destination_without_a_state_database_takes_a_conversation_with_no_closed_agents() {
        let fixture = Fixture::new();
        rollout(&fixture.from(), "root-1");
        std::fs::create_dir_all(fixture.to()).unwrap();

        transfer_codex(&fixture.from(), &fixture.to(), "root-1").unwrap();
        assert!(fixture
            .to()
            .join("sessions/2026/10/08/rollout-2026-10-08T10-00-00-root-1.jsonl")
            .is_file());
    }

    #[test]
    fn only_claude_and_codex_transcripts_carry_over() {
        let other = Profile::default();
        assert_eq!(
            other.transfer(&other, Kind::Cursor, "abc"),
            Err("Native transcript transfer is not supported for this provider".into())
        );
        assert_eq!(
            other.home(Kind::Cursor),
            Err("Cursor has no account home folder".into())
        );
    }

    #[test]
    fn rollouts_are_listed_once_for_every_lookup() {
        let fixture = Fixture::new();
        rollout(&fixture.from(), "a-1");
        rollout(&fixture.from(), "b-1");
        let rollouts = Rollouts::scan(&[fixture.from().join("sessions")]).unwrap();
        std::fs::remove_dir_all(fixture.from().join("sessions")).unwrap();
        assert!(rollouts.find("a-1").is_some());
        assert!(rollouts.find("b-1").is_some());
        assert!(rollouts.find("c-1").is_none());
    }
}
