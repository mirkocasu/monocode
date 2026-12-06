//! Claude Code's `.claude.json` keeps every project's history and grows to
//! several MB, so the few parts Monocode reads are kept until it changes.
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::SystemTime,
};

/// Inode and status-change time tell an atomic replace or in-place rewrite
/// apart from the previous file even when size and modification time match.
#[cfg(unix)]
type Identity = (u64, i64, i64);
#[cfg(not(unix))]
type Identity = ();
type Stamp = (SystemTime, u64, Identity);
type Cache = HashMap<PathBuf, (Stamp, Arc<Value>)>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn stamp(meta: &std::fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let identity = ();
    Some((meta.modified().ok()?, meta.len(), identity))
}

/// The config at `path` with only `mcpServers`, `oauthAccount` and each
/// project's `mcpServers`.
pub(crate) fn read(path: &Path) -> Option<Arc<Value>> {
    let metadata = std::fs::metadata(path).ok()?;
    let stamp = stamp(&metadata);
    if let Some(stamp) = stamp {
        if let Some((cached, config)) = CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
        {
            if *cached == stamp {
                return Some(config.clone());
            }
        }
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let config = Arc::new(prune(crate::util::jsonc::parse(&raw).ok()?));
    if let Some(stamp) = stamp {
        CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), (stamp, config.clone()));
    }
    Some(config)
}

fn prune(config: Value) -> Value {
    let Value::Object(mut config) = config else {
        return Value::Object(Map::new());
    };
    let mut kept = Map::new();
    for key in ["mcpServers", "oauthAccount"] {
        if let Some(value) = config.remove(key) {
            kept.insert(key.into(), value);
        }
    }
    if let Some(Value::Object(projects)) = config.remove("projects") {
        let projects = projects
            .into_iter()
            .map(|(path, mut project)| {
                let servers = project
                    .as_object_mut()
                    .and_then(|project| project.remove("mcpServers"));
                let mut entry = Map::new();
                entry.extend(servers.map(|servers| ("mcpServers".to_owned(), servers)));
                (path, Value::Object(entry))
            })
            .collect();
        kept.insert("projects".into(), Value::Object(projects));
    }
    Value::Object(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_once_per_change_and_keeps_only_what_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let config = json!({
            "oauthAccount": {"emailAddress": "ada@example.com"},
            "mcpServers": {"docs": {"command": "npx"}},
            "projects": {"/work": {"history": ["long"], "mcpServers": {"local": {}}}},
            "numStartups": 3
        });
        std::fs::write(&path, config.to_string()).unwrap();

        let first = read(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &read(&path).unwrap()));
        assert_eq!(
            *first,
            json!({
                "mcpServers": {"docs": {"command": "npx"}},
                "oauthAccount": {"emailAddress": "ada@example.com"},
                "projects": {"/work": {"mcpServers": {"local": {}}}}
            })
        );

        std::fs::write(&path, json!({"mcpServers": {"other": {}}}).to_string()).unwrap();
        let changed = read(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(*changed, json!({"mcpServers": {"other": {}}}));
    }

    #[cfg(unix)]
    #[test]
    fn a_same_size_replace_within_one_mtime_tick_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let record = |email: &str| {
            json!({
                "oauthAccount": {"emailAddress": email},
                "mcpServers": {"docs": {"command": "npx"}}
            })
            .to_string()
        };
        std::fs::write(&path, record("first@example.com")).unwrap();
        let first = read(&path).unwrap();
        assert_eq!(
            first["oauthAccount"]["emailAddress"],
            json!("first@example.com")
        );

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let staged = dir.path().join(".claude.json.staged");
        std::fs::write(&staged, record("other@example.com")).unwrap();
        assert_eq!(
            std::fs::metadata(&staged).unwrap().len(),
            std::fs::metadata(&path).unwrap().len()
        );
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&staged, &path).unwrap();

        let replaced = read(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &replaced));
        assert_eq!(
            replaced["oauthAccount"]["emailAddress"],
            json!("other@example.com")
        );
    }
}
