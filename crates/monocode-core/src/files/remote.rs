//! Keep host paths behind `remote://` paths at every workspace API boundary.
pub use crate::remote::commands::Command;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::path::Path;

const UNAVAILABLE: &str = "This isn’t available for projects on another machine yet.";
const OUTDATED: &str = "Update MonoCode Host in Connections settings to use this project’s files.";

pub fn is_remote(path: &Path) -> bool {
    path.to_str()
        .is_some_and(crate::util::paths::is_remote_path)
}

/// Run one of the bounded workspace commands a host offers.
/// This is synchronous, like the filesystem APIs; call from a background task.
pub fn run_remote_command(command: Command, args: Value) -> Result<Value, String> {
    run_with(command, args, |environment, params| {
        let connections = crate::remote::default_connections()?;
        let machine = connections.machine_for_environment(environment)?;
        connections.request(&machine.id, "workspace.run", params)
    })
}

pub(crate) fn run_with(
    command: Command,
    args: Value,
    request: impl FnOnce(&str, Value) -> Result<Value, String>,
) -> Result<Value, String> {
    let (environment, args) = host_arguments(args)?;
    let result = request(&environment, json!({"command":command.name(),"args":args}))
        .map_err(workspace_error)?;
    let cwd = args.get("cwd").and_then(Value::as_str).unwrap_or("");
    Ok(command.qualify(&environment, cwd, result))
}

pub(crate) fn command<T: DeserializeOwned>(command: Command, args: Value) -> Result<T, String> {
    serde_json::from_value(run_remote_command(command, args)?)
        .map_err(|error| format!("Invalid remote workspace response: {error}"))
}

/// Whether `error` came from a host too old to know the command it was asked.
pub(crate) fn host_outdated(error: &str) -> bool {
    error == OUTDATED
}

fn workspace_error(error: String) -> String {
    let lower = error.to_ascii_lowercase();
    if [
        "unsupported host method",
        "unsupported remote operation",
        "unsupported workspace command",
    ]
    .iter()
    .any(|message| lower.contains(message))
    {
        OUTDATED.into()
    } else {
        error
    }
}

/// The arguments with every path replaced by its host path, and the machine
/// they all belong to.
fn host_arguments(args: Value) -> Result<(String, Value), String> {
    let Value::Object(mut args) = args else {
        return Err("Invalid workspace arguments".into());
    };
    let mut environment = None;
    for (key, value) in &mut args {
        if matches!(
            key.as_str(),
            "path" | "cwd" | "parent" | "from" | "destParent" | "paths"
        ) {
            to_host(value, &mut environment)?;
        } else if key == "options" {
            if let Some(options) = value.as_object_mut() {
                to_host(
                    options.get_mut("cwd").ok_or("Invalid search workspace")?,
                    &mut environment,
                )?;
            }
        }
    }
    Ok((environment.ok_or(UNAVAILABLE)?, Value::Object(args)))
}

fn to_host(value: &mut Value, environment: &mut Option<String>) -> Result<(), String> {
    if let Value::Array(values) = value {
        for value in values {
            to_host(value, environment)?;
        }
    } else if let Value::String(path) = value {
        let remote = crate::util::paths::parse_remote_path(path)
            .ok_or("Files can only be copied or moved within one machine.")?;
        if environment
            .as_ref()
            .is_some_and(|env| env != &remote.environment_id)
        {
            return Err("Files can only be copied or moved within one machine.".into());
        }
        *environment = Some(remote.environment_id);
        *path = remote.host_path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_routes_paths_and_preserves_remote_failure_without_local_fallback() {
        let result = run_with(Command::ListDir, json!({"path":"remote://env/home/code"}), |environment, params| {
            assert_eq!(environment, "env");
            assert_eq!(params, json!({"command":"list_dir","args":{"path":"/home/code"}}));
            Ok(json!([{"name":"a.txt","path":"/home/code/a.txt","isDir":false,"ignored":false}]))
        }).unwrap();
        assert_eq!(result[0]["path"], "remote://env/home/code/a.txt");
        let error = run_with(
            Command::ReadBinaryFile,
            json!({"path":"remote://env/home/code/a.txt"}),
            |_, _| Err("Host disconnected".into()),
        )
        .unwrap_err();
        assert_eq!(error, "Host disconnected");
        let error = run_with(
            Command::ReadBinaryFile,
            json!({"path":"remote://env/home/code/a.txt"}),
            |_, _| Err("Unsupported host method".into()),
        )
        .unwrap_err();
        assert_eq!(error, OUTDATED);
    }

    #[test]
    fn git_replies_join_the_working_copy_and_selected_paths_become_host_paths() {
        let result = run_with(
            Command::GitDiffIndex,
            json!({"cwd":"remote://linux/code"}),
            |_, params| {
                assert_eq!(params["args"], json!({"cwd":"/code"}));
                Ok(json!({"files":[{"path":"a.txt","relative":"a.txt"}]}))
            },
        )
        .unwrap();
        assert_eq!(result["files"][0]["path"], "remote://linux/code/a.txt");
        run_with(
            Command::StatFiles,
            json!({"paths":["remote://linux/code/a.txt"]}),
            |environment, params| {
                assert_eq!(environment, "linux");
                assert_eq!(params["args"]["paths"], json!(["/code/a.txt"]));
                Ok(json!([]))
            },
        )
        .unwrap();
    }

    #[test]
    fn rejects_cross_machine_copies() {
        assert!(host_arguments(
            json!({"from":"remote://a/home/code/a", "destParent":"remote://b/home/code"})
        )
        .is_err());
        assert!(
            host_arguments(json!({"from":"remote://a/home/code/a", "destParent":"/tmp"})).is_err()
        );
        assert!(host_arguments(json!({"message":"no path"})).is_err());
    }

    #[test]
    fn maps_nested_search_and_workspace_results_without_exposing_host_paths() {
        let result = run_with(
            Command::SearchProject,
            json!({"options":{"cwd":"remote://windows/C:/code", "query":"needle"}}),
            |environment, params| {
                assert_eq!(environment, "windows");
                assert_eq!(params["args"]["options"]["cwd"], "C:/code");
                Ok(json!({"matches":[{"path":"C:/code/a.txt"}]}))
            },
        )
        .unwrap();
        assert_eq!(
            result["matches"][0]["path"],
            "remote://windows/C:/code/a.txt"
        );
    }
}
