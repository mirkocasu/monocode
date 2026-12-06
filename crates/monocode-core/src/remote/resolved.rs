//! What a host answered about itself and its projects, kept for a short while.
//! Every chat refresh, branch menu and model picker needs the same two facts,
//! and asking costs one to several round trips each time.
use super::Connections;
use crate::util::paths::path_key;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Resolved {
    projects: HashMap<(String, String), (Instant, String)>,
    descriptors: HashMap<String, (Instant, Value)>,
}

impl Resolved {
    pub(super) fn forget_machine(&mut self, machine: &str) {
        self.projects.retain(|(id, _), _| id != machine);
        self.descriptors.remove(machine);
    }
}

impl Connections {
    fn resolved(&self) -> std::sync::MutexGuard<'_, Resolved> {
        self.resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The host's project that holds `host_path`, itself or as one of its
    /// worktrees, which commonly live beside rather than under the checkout.
    /// `None` when the host has no such project.
    pub fn project_id(&self, machine: &str, host_path: &str) -> Result<Option<String>, String> {
        let key = (machine.to_owned(), path_key(host_path));
        if let Some((at, id)) = self.resolved().projects.get(&key) {
            if at.elapsed() < TTL {
                return Ok(Some(id.clone()));
            }
        }
        let Some(id) = self.discover_project(machine, &key.1)? else {
            return Ok(None);
        };
        self.resolved()
            .projects
            .insert(key, (Instant::now(), id.clone()));
        Ok(Some(id))
    }

    /// Drops what `project_id` remembered, after the host refused the id.
    pub fn forget_project(&self, machine: &str, host_path: &str) {
        self.resolved()
            .projects
            .remove(&(machine.to_owned(), path_key(host_path)));
    }

    fn discover_project(&self, machine: &str, wanted: &str) -> Result<Option<String>, String> {
        let projects = self.request(machine, "projects.list", json!({}))?;
        let projects = projects
            .as_array()
            .ok_or("Invalid remote projects response")?;
        let id_of = |project: &Value| project["id"].as_str().map(str::to_owned);
        if let Some(project) = projects.iter().find(|project| {
            project["cwd"]
                .as_str()
                .is_some_and(|cwd| path_key(cwd) == wanted)
        }) {
            return Ok(id_of(project));
        }
        for candidate in projects {
            let listed = self.request(
                machine,
                "git.worktrees",
                json!({"projectId":candidate["id"]}),
            );
            let holds = listed.is_ok_and(|listed| {
                listed["worktrees"].as_array().is_some_and(|trees| {
                    trees.iter().any(|tree| {
                        tree["missing"] != true
                            && tree["path"]
                                .as_str()
                                .is_some_and(|path| path_key(path) == wanted)
                    })
                })
            });
            if holds {
                return Ok(id_of(candidate));
            }
        }
        Ok(None)
    }

    /// The host's `environment.describe` answer, up to a minute old.
    pub fn descriptor(&self, machine: &str) -> Result<Value, String> {
        if let Some((at, descriptor)) = self.resolved().descriptors.get(machine) {
            if at.elapsed() < TTL {
                return Ok(descriptor.clone());
            }
        }
        let descriptor = self.request(machine, "environment.describe", json!({}))?;
        self.resolved()
            .descriptors
            .insert(machine.to_owned(), (Instant::now(), descriptor.clone()));
        Ok(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::test_host::host_fixture;

    fn describe() -> Value {
        json!({ "result": { "protocolVersion": 1, "environmentId": "env", "name": "Server" }})
    }
    fn connected(replies: Vec<Value>) -> (Connections, String, impl FnOnce() -> usize) {
        let mut all = vec![describe()];
        all.extend(replies);
        let (url, requests, server) = host_fixture(all);
        let dir = tempfile::tempdir().unwrap();
        let client = Connections::new(dir.path());
        let machine = client.connect("".into(), url, "a".repeat(43)).unwrap();
        (client, machine.id, move || {
            let _dir = dir;
            server.join().unwrap();
            requests.iter().count()
        })
    }

    #[test]
    fn a_project_is_looked_up_once_however_often_it_is_asked_for() {
        let (client, machine, finish) = connected(vec![
            json!({ "result": [{ "id": "p1", "cwd": "/home/code" }] }),
        ]);
        for _ in 0..3 {
            assert_eq!(
                client
                    .project_id(&machine, "/home/code/")
                    .unwrap()
                    .as_deref(),
                Some("p1")
            );
        }
        assert_eq!(finish(), 2, "the pairing and one projects.list");
    }

    #[test]
    fn a_worktree_beside_its_project_is_found_through_the_project_and_remembered() {
        let (client, machine, finish) = connected(vec![
            json!({ "result": [{ "id": "p1", "cwd": "/home/code" }, { "id": "p2", "cwd": "/srv/app" }] }),
            json!({ "result": { "worktrees": [{ "path": "/home/code" }] } }),
            json!({ "result": { "worktrees": [{ "path": "/srv/app" }, { "path": "/srv/app-feature" }] } }),
        ]);
        for _ in 0..2 {
            assert_eq!(
                client
                    .project_id(&machine, "/srv/app-feature")
                    .unwrap()
                    .as_deref(),
                Some("p2")
            );
        }
        assert_eq!(finish(), 4);
    }

    #[test]
    fn a_forgotten_project_is_looked_up_again() {
        let (client, machine, finish) = connected(vec![
            json!({ "result": [{ "id": "p1", "cwd": "/home/code" }] }),
            json!({ "result": [{ "id": "p9", "cwd": "/home/code" }] }),
        ]);
        assert_eq!(
            client
                .project_id(&machine, "/home/code")
                .unwrap()
                .as_deref(),
            Some("p1")
        );
        client.forget_project(&machine, "/home/code");
        assert_eq!(
            client
                .project_id(&machine, "/home/code")
                .unwrap()
                .as_deref(),
            Some("p9")
        );
        assert_eq!(finish(), 3);
    }

    #[test]
    fn disconnecting_forgets_what_the_machine_said() {
        let (client, machine, finish) = connected(vec![
            json!({ "result": { "protocolVersion": 1, "environmentId": "env", "providers": ["codex"] } }),
        ]);
        assert_eq!(
            client.descriptor(&machine).unwrap()["providers"][0],
            "codex"
        );
        assert_eq!(
            client.descriptor(&machine).unwrap()["providers"][0],
            "codex"
        );
        assert_eq!(finish(), 2, "the pairing and one describe");
        client.disconnect(&machine).unwrap();
        assert!(client.descriptor(&machine).is_err());
    }
}
