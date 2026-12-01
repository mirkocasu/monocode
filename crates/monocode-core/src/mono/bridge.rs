//! Session-scoped local app access. Provider children inherit only their own
//! capability; all requests are checked again against the Mono's project list.
use crate::{
    loopback::{self, Capability},
    util::ids::{content_hash, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpStream,
    path::Path,
    sync::{mpsc, Arc},
    time::Duration,
};

pub const HELP: &str = r#"MonoCode app access
Usage: monocode-gpui app ACTION --json '{...}' [--request-id ID]
Pass --input FILE or --input - to read a JSON object instead.
Actions:
models.list {}
sessions.list {project?}
sessions.read {sessionId,project?,before?,limit?,maxChars?}
sessions.start {prompt,project?,harness?,model?,modelSettings?,effort?,runtimeMode?,title?,draft?,reveal?,workspaceMode?,worktreeBase?,worktreeCwd?,placement?,besideSessionId?,notifyOnComplete?}
sessions.send {sessionId,prompt,project?,notifyOnComplete?}
sessions.draft {sessionId,prompt,project?}
sessions.stop / sessions.archive / sessions.delete {sessionId,project?}
worktrees.list {project?}
worktrees.create {branch,base?,existing?,project?}
folders.list {project?}
folders.move {sessionId,folderId?,newFolderName?,project?}
notes.list {limit?,offset?}; notes.read {id}; notes.write {id?,title?,body?,tags?}
artifacts.list {kind?,limit?,offset?}; artifacts.read {id}; artifacts.write {id?,kind:"document",title,body,summary?}
soul.read {}; soul.update {text,expectedHash}
memory.read {topic?}; memory.search {query,since?}; memory.add {fact,topic?,until?}; memory.replace {find,fact,topic?,until?}; memory.remove {find,topic?}
habits.list {}; habits.add {name,instructions,schedule:{kind,time?,minute?,dayOfWeek?}}; habits.update {id,name?,instructions?,schedule?,enabled?}; habits.run {id}; habits.remove {id}
chat.card {type:"pr",repo?,number,note?} / {type:"session",sessionId,note?} / {type:"choices",options:[text]} / {type:"habit",name,instructions,schedule}
Ordinary Operator sessions are visible in project history. Mono launches follow its Show started sessions preference. reveal defaults to false and controls navigation, not history visibility. placement right/down explicitly opens a split beside besideSessionId (or the caller).
sessions.read returns up to three prose exchanges and nextBefore for older turns; pass that turn ID as before.
notes.write requires body for a new note; existing notes accept title, body or tags independently.
Artifacts, memory, soul, habits, cards and notifyOnComplete:true require a Mono.
The CLI returns {ok,result,requestId}. Retry uncertain mutations with the same request ID and identical input.
Assigned projects alone may be addressed. Credentials are provided in the environment; never print them.
"#;
#[derive(Serialize, Deserialize)]
struct Wire {
    session: i64,
    token: String,
    request_id: String,
    action: String,
    input: Value,
}
pub struct Call {
    pub session: i64,
    pub request_id: String,
    pub action: String,
    pub input: Value,
    pub reply: mpsc::Sender<Result<Value, String>>,
}
pub struct Server {
    listener: loopback::Listener,
    secret: Arc<String>,
}
impl Server {
    pub fn start() -> Result<(Self, async_channel::Receiver<Call>), String> {
        let secret = Arc::new(new_id() + &new_id());
        let (tx, rx) = async_channel::bounded(32);
        let key = secret.clone();
        let listener = loopback::Listener::start(move |stream| {
            let _ = serve(stream, &key, &tx);
        })?;
        Ok((Self { listener, secret }, rx))
    }
    pub fn environment(&self, session: i64) -> HashMap<String, String> {
        HashMap::from([
            (ENV_ENDPOINT.into(), self.listener.endpoint().to_owned()),
            (ENV_TOKEN.into(), token(&self.secret, session)),
            (ENV_SESSION.into(), session.to_string()),
        ])
    }
}
fn token(secret: &str, session: i64) -> String {
    content_hash(&format!("{secret}:{session}"))
}
fn serve(
    mut stream: TcpStream,
    secret: &str,
    tx: &async_channel::Sender<Call>,
) -> Result<(), String> {
    let line = loopback::read_request(&stream, MAX_WIRE_BYTES)?;
    let wire: Wire = serde_json::from_str(&line).map_err(|_| "Invalid app request")?;
    if !loopback::tokens_match(&wire.token, &token(secret, wire.session))
        || !wire.input.is_object()
        || wire.request_id.len() > 128
        || wire.request_id.is_empty()
    {
        return Err("Invalid app capability".into());
    }
    let (reply, result) = mpsc::channel();
    let request_id = wire.request_id;
    tx.send_blocking(Call {
        session: wire.session,
        request_id: request_id.clone(),
        action: wire.action,
        input: wire.input,
        reply,
    })
    .map_err(|_| "App closed")?;
    let response = match result.recv_timeout(Duration::from_secs(60)) {
        Ok(Ok(value)) => json!({"ok":true,"result":value,"requestId":request_id}),
        Ok(Err(error)) => json!({"ok":false,"error":error,"requestId":request_id}),
        Err(_) => {
            json!({"ok":false,"error":"App request timed out; retry using the same request ID","requestId":request_id})
        }
    };
    writeln!(stream, "{response}").map_err(|e| e.to_string())
}
/// Runs before any GUI initialization, so a provider tool never opens a window.
pub fn client(args: &[String]) -> Result<Value, String> {
    if args
        .first()
        .is_none_or(|s| matches!(s.as_str(), "help" | "--help" | "-h"))
    {
        return Ok(json!({"help":HELP}));
    }
    let action = args[0].clone();
    let mut input = json!({});
    let mut request_id = new_id();
    let mut args = args[1..].iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => {
                input = serde_json::from_str(args.next().ok_or("--json needs JSON")?)
                    .map_err(|e| e.to_string())?
            }
            "--input" => {
                let path = args.next().ok_or("--input needs a path")?;
                let text = if path == "-" {
                    let mut text = String::new();
                    std::io::stdin()
                        .take(1_048_577)
                        .read_to_string(&mut text)
                        .map_err(|e| e.to_string())?;
                    text
                } else {
                    std::fs::read_to_string(path).map_err(|e| e.to_string())?
                };
                if text.len() > 1_048_576 {
                    return Err("Input too large".into());
                }
                input = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            }
            "--request-id" => request_id = args.next().ok_or("--request-id needs an ID")?.clone(),
            json if json.starts_with('{') => {
                input = serde_json::from_str(json).map_err(|e| e.to_string())?
            }
            _ => return Err(format!("Unknown app argument: {arg}")),
        }
    }
    call(action, input, request_id)
}

/// One authenticated request to the running app, with the capability this
/// provider process inherited.
fn call(action: String, input: Value, request_id: String) -> Result<Value, String> {
    let endpoint = std::env::var(ENV_ENDPOINT)
        .map_err(|_| "App access is unavailable outside a Mono's provider process")?;
    let token = std::env::var(ENV_TOKEN).map_err(|_| "App capability missing")?;
    let session = std::env::var(ENV_SESSION)
        .map_err(|_| "App session missing")?
        .parse()
        .map_err(|_| "Invalid app session")?;
    let wire = Wire {
        session,
        token,
        request_id,
        action,
        input,
    };
    let request = serde_json::to_string(&wire).map_err(|e| e.to_string())?;
    let line = loopback::exchange(
        "app",
        &endpoint,
        &request,
        Duration::from_secs(65),
        MAX_RESPONSE_BYTES,
    )?;
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

/// The MCP server a Mono's provider reaches the app through: one long-lived
/// stdio child per provider process, instead of a shell and a fresh app
/// executable for every call.
pub const MCP_SERVER: &str = "monocode_app";
/// Claude's allowlist entry: the app checks every call against the Mono's own
/// capability and projects, so it needs no second permission check.
pub const CLAUDE_ALLOWED_TOOLS: &str = "mcp__monocode_app";
const ENV_ENDPOINT: &str = "MONOCODE_APP_ENDPOINT";
const ENV_TOKEN: &str = "MONOCODE_APP_TOKEN";
const ENV_SESSION: &str = "MONOCODE_APP_SESSION";
const ENV_KEYS: [&str; 3] = [ENV_ENDPOINT, ENV_TOKEN, ENV_SESSION];
const CAPABILITY: Capability = Capability {
    server: MCP_SERVER,
    env_keys: &ENV_KEYS,
    subcommand: "app-mcp",
};
const MAX_WIRE_BYTES: usize = 1_048_576;
const MAX_RESPONSE_BYTES: usize = 4_194_304;
const MAX_FRAME: usize = 4 * 1024 * 1024;

/// The app executable a provider launches as the stdio server, when this turn
/// is a Mono's and carries the capability.
fn executable<'a>(
    executable: Option<&'a Path>,
    environment: &HashMap<String, String>,
) -> Option<&'a str> {
    executable
        .filter(|_| CAPABILITY.configured(environment))?
        .to_str()
}

/// Claude's stdio server entry for a Mono, or None without app access.
pub fn mcp_server(
    mono_executable: Option<&Path>,
    environment: &HashMap<String, String>,
) -> Option<Value> {
    Some(CAPABILITY.stdio_server(executable(mono_executable, environment)?))
}

/// ACP's stdio server shape, which names the server and passes its env.
pub fn acp_server(
    mono_executable: Option<&Path>,
    environment: &HashMap<String, String>,
) -> Option<Value> {
    Some(CAPABILITY.acp_server(executable(mono_executable, environment)?, environment))
}

pub fn configure_codex(
    command: &mut std::process::Command,
    mono_executable: Option<&Path>,
    environment: &HashMap<String, String>,
) {
    let Some(executable) = executable(mono_executable, environment) else {
        return;
    };
    // The app checks every call against the Mono's own capability and
    // projects. Without this, Codex's auto-review spends a model call (~3s)
    // approving each one.
    CAPABILITY.configure_codex(
        command,
        executable,
        &[("default_tools_approval_mode", json!("approve"))],
    );
}

pub fn tool_definitions() -> Vec<Value> {
    vec![json!({
        "name": "app",
        "description": format!("Run a MonoCode app action: sessions, worktrees, folders, notes, artifacts, soul, memory, habits and chat cards. Pass the action name and its JSON input. Retry an uncertain mutation with the same requestId and identical input.\n\n{HELP}"),
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "description": "For example memory.add or sessions.start"},
                "input": {"type": "object", "description": "The action's input object"},
                "requestId": {"type": "string", "maxLength": 128, "description": "Reuse when retrying an uncertain mutation"}
            },
            "required": ["action"],
            "additionalProperties": false
        },
        "annotations": {"openWorldHint": false}
    })]
}

fn call_tool(params: &Value) -> Value {
    let arguments = &params["arguments"];
    let result = if params["name"].as_str() != Some("app") {
        Err("Unknown MonoCode app tool".to_string())
    } else if let Some(action) = arguments["action"].as_str() {
        let input = match &arguments["input"] {
            Value::Null => json!({}),
            input => input.clone(),
        };
        let request_id = arguments["requestId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map_or_else(new_id, str::to_owned);
        call(action.to_owned(), input, request_id)
    } else {
        Err("action is required".to_string())
    };
    match result {
        Ok(value) => {
            let failed = value.get("ok") == Some(&Value::Bool(false));
            loopback::tool_result(value.to_string(), failed)
        }
        Err(error) => loopback::tool_result(error, true),
    }
}

fn mcp_response(request: Value) -> Option<Value> {
    loopback::mcp_response(&request, MCP_SERVER, tool_definitions, call_tool)
}

/// Runs before GUI initialization. stdout carries MCP JSON-RPC frames only.
pub fn mcp_stdio() -> Result<(), String> {
    loopback::mcp_stdio(MAX_FRAME, mcp_response)
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    fn send(
        server: &Server,
        session: i64,
        credential: String,
    ) -> std::thread::JoinHandle<Option<Value>> {
        let endpoint = server.listener.endpoint().to_owned();
        std::thread::spawn(move || {
            let mut stream = TcpStream::connect(endpoint).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let wire = Wire {
                session,
                token: credential,
                request_id: "read-1".into(),
                action: "models.list".into(),
                input: json!({}),
            };
            writeln!(stream, "{}", serde_json::to_string(&wire).unwrap()).unwrap();
            let mut result = String::new();
            let _ = BufReader::new(stream).read_line(&mut result);
            serde_json::from_str(&result).ok()
        })
    }
    #[test]
    fn mcp_server_offers_one_app_tool_only_to_a_mono_with_app_access() {
        let mono = Path::new("/bin/monocode-gpui");
        let (server, _rx) = Server::start().unwrap();
        let environment = server.environment(7);
        assert!(mcp_server(None, &environment).is_none());
        assert!(mcp_server(Some(mono), &HashMap::new()).is_none());
        let entry = mcp_server(Some(mono), &environment).unwrap();
        assert_eq!(entry["args"], json!(["app-mcp"]));
        let mut codex = std::process::Command::new("codex");
        configure_codex(&mut codex, Some(mono), &environment);
        let args: Vec<_> = codex
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(
            &r#"mcp_servers.monocode_app.default_tools_approval_mode="approve""#.to_string()
        ));
        let acp = acp_server(Some(mono), &environment).unwrap();
        assert_eq!(acp["name"], MCP_SERVER);
        assert_eq!(acp["env"].as_array().unwrap().len(), 3);

        let list = mcp_response(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "app");
        let unknown = mcp_response(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"other","arguments":{}}})).unwrap();
        assert_eq!(unknown["result"]["isError"], true);
        let missing = mcp_response(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"app","arguments":{}}})).unwrap();
        assert_eq!(missing["result"]["isError"], true);
        assert!(
            mcp_response(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none()
        );
    }
    #[test]
    fn capability_is_bound_to_its_session_and_only_authenticated_calls_reach_the_app() {
        let (server, rx) = Server::start().unwrap();
        let credential = server.environment(7)["MONOCODE_APP_TOKEN"].clone();
        assert_ne!(credential, server.environment(8)["MONOCODE_APP_TOKEN"]);
        assert!(send(&server, 8, credential.clone())
            .join()
            .unwrap()
            .is_none());
        assert!(rx.try_recv().is_err());
        let request = send(&server, 7, credential);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let call = loop {
            if let Ok(call) = rx.try_recv() {
                break call;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "authenticated request was not dispatched"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(call.session, 7);
        call.reply.send(Ok(json!({"models":[]}))).unwrap();
        assert_eq!(request.join().unwrap().unwrap()["ok"], true);
    }
}
