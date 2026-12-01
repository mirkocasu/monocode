//! Claude Code's `.claude.json` keeps every project's history and grows to
//! several MB, so the few parts Monocode reads are kept until it changes.
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

type Stamp = (Option<SystemTime>, u64);
type Cache = HashMap<PathBuf, (Stamp, Arc<Value>)>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

/// The config at `path` with only `mcpServers`, `oauthAccount` and each
/// project's `mcpServers`.
pub(crate) fn read(path: &Path) -> Option<Arc<Value>> {
    let metadata = std::fs::metadata(path).ok()?;
    let stamp = (metadata.modified().ok(), metadata.len());
    if let Some((cached, config)) = CACHE.lock().unwrap().get(path) {
        if *cached == stamp {
            return Some(config.clone());
        }
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let config = Arc::new(prune(crate::util::jsonc::parse(&raw).ok()?));
    CACHE
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), (stamp, config.clone()));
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
}
