//! Branch and worktree RPCs shared with the original remote project pickers.
use super::{Branch, Snapshot, Worktree};
use crate::remote::{default_connections, Connections};
use crate::util::paths::{parse_remote_path, remote_path};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

#[derive(Deserialize)]
struct Trees {
    worktrees: Vec<Worktree>,
}
#[derive(Deserialize)]
struct Branches {
    current: Option<String>,
    branches: Vec<String>,
    remotes: Vec<RemoteBranch>,
}
#[derive(Deserialize)]
struct RemoteBranch {
    name: String,
    remote: String,
}

struct Context {
    connections: Arc<Connections>,
    machine: String,
    project: String,
    environment: String,
    cwd: String,
}
impl Context {
    fn request(&self, method: &str, mut params: Value) -> Result<Value, String> {
        params["projectId"] = json!(self.project);
        params["cwd"] = json!(self.cwd);
        let reply = self.connections.request(&self.machine, method, params);
        if reply.is_err() {
            self.connections.forget_project(&self.machine, &self.cwd);
        }
        reply
    }
    fn trees(&self) -> Result<Vec<Worktree>, String> {
        let listed: Trees = decode(self.request("git.worktrees", json!({}))?)?;
        Ok(listed
            .worktrees
            .into_iter()
            .map(|mut tree| {
                tree.path = remote_path(&self.environment, &tree.path);
                tree
            })
            .collect())
    }
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| format!("Invalid remote Git response: {error}"))
}
fn context(cwd: &Path) -> Result<Context, String> {
    context_with(default_connections()?, cwd)
}
fn context_with(connections: Arc<Connections>, cwd: &Path) -> Result<Context, String> {
    let remote = parse_remote_path(&cwd.to_string_lossy()).ok_or("Invalid remote working copy")?;
    let machine = connections
        .machine_for_environment(&remote.environment_id)?
        .id;
    let project = connections
        .project_id(&machine, &remote.host_path)?
        .ok_or("Choose an available worktree of this project")?;
    Ok(Context {
        connections,
        machine,
        project,
        environment: remote.environment_id,
        cwd: remote.host_path,
    })
}
fn key(path: &str) -> String {
    crate::util::paths::path_key(path)
}

pub(super) fn snapshot(cwd: &Path) -> Result<Snapshot, String> {
    snapshot_in(context(cwd)?, cwd)
}
fn snapshot_in(context: Context, cwd: &Path) -> Result<Snapshot, String> {
    let branches: Branches = decode(context.request("git.branches", json!({}))?)?;
    let trees = context.trees()?;
    Ok(Snapshot {
        detached: branches.current.is_none(),
        current: branches.current,
        linked: trees
            .iter()
            .any(|tree| !tree.main && key(&tree.path) == key(&cwd.to_string_lossy())),
        branches: branches
            .branches
            .into_iter()
            .map(|name| Branch { name, remote: None })
            .chain(branches.remotes.into_iter().map(|branch| Branch {
                name: branch.name,
                remote: Some(branch.remote),
            }))
            .collect(),
        worktrees: trees,
    })
}
pub(super) fn worktrees(cwd: &Path) -> Result<Vec<Worktree>, String> {
    context(cwd)?.trees()
}
pub(super) fn checkout(cwd: &Path, branch: &Branch) -> Result<(), String> {
    context(cwd)?.request(
        "git.switch",
        json!({"branch":branch.name,"remote":branch.remote}),
    )?;
    Ok(())
}
pub(super) fn create_branch(cwd: &Path, branch: &str) -> Result<(), String> {
    context(cwd)?.request("git.createBranch", json!({"branch":branch}))?;
    Ok(())
}
pub(super) fn create_worktree(
    cwd: &Path,
    branch: &str,
    base: Option<&str>,
    existing: bool,
) -> Result<Worktree, String> {
    let context = context(cwd)?;
    let mut tree: Worktree = decode(context.request(
        "git.worktreeCreate",
        json!({"branch":branch,"base":base.unwrap_or("HEAD"),"existing":existing}),
    )?)?;
    tree.path = remote_path(&context.environment, &tree.path);
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::test_host::host_fixture;

    #[test]
    fn branch_snapshots_find_their_project_once() {
        let branches = json!({"result":{"current":"main","branches":["main"],"remotes":[]}});
        let trees = json!({"result":{"worktrees":[{"path":"/home/code","branch":"main","head":"abc","main":true,"missing":false}]}});
        let (url, requests, server) = host_fixture(vec![
            json!({"result":{"protocolVersion":1,"environmentId":"env","name":"Server"}}),
            json!({"result":[{"id":"p1","cwd":"/home/code"}]}),
            branches.clone(),
            trees.clone(),
            branches,
            trees,
        ]);
        let dir = tempfile::tempdir().unwrap();
        let connections = Arc::new(Connections::new(dir.path()));
        connections.connect("".into(), url, "a".repeat(43)).unwrap();
        let cwd = Path::new("remote://env/home/code");
        for _ in 0..2 {
            let context = context_with(connections.clone(), cwd).unwrap();
            let snapshot = snapshot_in(context, cwd).unwrap();
            assert_eq!(snapshot.current.as_deref(), Some("main"));
            assert_eq!(snapshot.worktrees[0].path, "remote://env/home/code");
        }
        server.join().unwrap();
        let listed = requests
            .iter()
            .filter(|request| request.payload["method"] == "projects.list")
            .count();
        assert_eq!(listed, 1);
    }
}
