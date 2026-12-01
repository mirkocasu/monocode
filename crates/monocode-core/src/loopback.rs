//! The loopback plumbing of the app bridge and the visual bridge: one TCP
//! listener, one line-framed request/response exchange, one capability
//! description for the provider MCP configurations, and one MCP stdio loop.
//! Each bridge keeps its own wire format and rules on top of these.
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

const MAX_CONNECTIONS: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait after a failed accept, so a descriptor shortage doesn't spin.
const MAX_ACCEPT_BACKOFF: Duration = Duration::from_secs(1);
pub const BUSY: &str = r#"{"ok":false,"error":"The app is busy; retry shortly"}"#;

/// A loopback listener that runs `serve` on its own thread per connection.
/// Dropping it stops the accept loop.
pub struct Listener {
    endpoint: String,
    stop: Arc<AtomicBool>,
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the blocking accept so its thread sees the stop flag.
        let _ = TcpStream::connect(&self.endpoint);
    }
}
impl Listener {
    pub fn start(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let endpoint = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let owner = stop.clone();
        std::thread::spawn(move || {
            accept_loop(
                || listener.accept().map(|(stream, _)| stream),
                &owner,
                Arc::new(serve),
                MAX_ACCEPT_BACKOFF,
            )
        });
        Ok(Self { endpoint, stop })
    }
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

/// Accepts until `stop`. A failed accept (an aborted connection, no free
/// descriptors) is logged and retried after a growing pause; a connection over
/// the limit is told the app is busy instead of being dropped unanswered.
fn accept_loop(
    mut accept: impl FnMut() -> std::io::Result<TcpStream>,
    stop: &AtomicBool,
    serve: Arc<dyn Fn(TcpStream) + Send + Sync>,
    max_backoff: Duration,
) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut failures = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let mut stream = match accept() {
            Ok(stream) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                eprintln!("loopback accept failed: {error}");
                failures += 1;
                std::thread::sleep((max_backoff / 20 * failures).min(max_backoff));
                continue;
            }
        };
        failures = 0;
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::Relaxed);
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            let _ = writeln!(stream, "{BUSY}");
            continue;
        }
        let serve = serve.clone();
        let active = active.clone();
        std::thread::spawn(move || {
            serve(stream);
            active.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// The request line a client sent, at most `max` bytes.
pub fn read_request(stream: &TcpStream, max: usize) -> Result<String, String> {
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream.take((max + 1) as u64))
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.len() > max || !line.ends_with('\n') {
        return Err("Invalid request".into());
    }
    Ok(line)
}

/// Whether two capability tokens are equal, in time independent of where they differ.
pub fn tokens_match(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |diff, (a, b)| diff | a ^ b)
            == 0
}

/// Sends one request line to the app and returns its response line. `what`
/// names the bridge in error messages.
pub fn exchange(
    what: &str,
    endpoint: &str,
    request: &str,
    read_timeout: Duration,
    max_response: usize,
) -> Result<String, String> {
    let endpoint: SocketAddr = endpoint
        .parse()
        .map_err(|_| format!("Invalid {what} endpoint"))?;
    if !endpoint.ip().is_loopback() {
        return Err(format!("The {what} endpoint must be on this machine"));
    }
    let mut stream =
        TcpStream::connect_timeout(&endpoint, CONNECT_TIMEOUT).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    writeln!(stream, "{request}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream.take((max_response + 1) as u64))
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.len() > max_response || line.is_empty() {
        return Err(format!("The {what} response is unavailable"));
    }
    Ok(line)
}

/// What a provider needs to reach one bridge through a stdio MCP server: the
/// server's name, the environment keys that carry its capability, and the
/// app subcommand that serves it.
pub struct Capability {
    pub server: &'static str,
    pub env_keys: &'static [&'static str],
    pub subcommand: &'static str,
}
impl Capability {
    pub fn configured(&self, environment: &HashMap<String, String>) -> bool {
        self.env_keys
            .iter()
            .all(|key| environment.contains_key(*key))
    }
    /// Claude's stdio server entry.
    pub fn stdio_server(&self, executable: &str) -> Value {
        json!({"type":"stdio","command":executable,"args":[self.subcommand]})
    }
    /// ACP's stdio server shape, which names the server and passes its env.
    pub fn acp_server(&self, executable: &str, environment: &HashMap<String, String>) -> Value {
        let mut server = self.stdio_server(executable);
        if let Some(object) = server.as_object_mut() {
            object.remove("type");
        }
        server["name"] = self.server.into();
        server["env"] = self
            .env_keys
            .iter()
            .map(|key| json!({"name":key,"value":environment[*key]}))
            .collect::<Vec<_>>()
            .into();
        server
    }
    /// Codex `-c` overrides; the token travels in the environment, never in the arguments.
    pub fn configure_codex(
        &self,
        command: &mut std::process::Command,
        executable: &str,
        extra: &[(&str, Value)],
    ) {
        let settings = [
            ("command", json!(executable)),
            ("args", json!([self.subcommand])),
            ("env_vars", json!(self.env_keys)),
        ];
        for (key, value) in settings.iter().chain(extra) {
            // JSON's strings and arrays are valid TOML literals for these values.
            command.args(["-c", &format!("mcp_servers.{}.{key}={value}", self.server)]);
        }
    }
}

/// The reply of an MCP server to `request`, or None for a notification.
/// `call` answers `tools/call` with the result object.
pub fn mcp_response(
    request: &Value,
    server: &str,
    tools: impl FnOnce() -> Vec<Value>,
    call: impl FnOnce(&Value) -> Value,
) -> Option<Value> {
    let id = request.get("id")?.clone();
    let result = match request["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": server, "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => Ok(call(&request["params"])),
        _ => Err(json!({"code":-32601,"message":"Method not found"})),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
    })
}

/// An MCP tool result carrying `text`.
pub fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

/// Serves MCP over stdin and stdout until stdin closes. Runs before GUI
/// initialization, and stdout carries JSON-RPC frames only.
pub fn mcp_stdio(
    max_frame: usize,
    mut respond: impl FnMut(Value) -> Option<Value>,
) -> Result<(), String> {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let mut line = String::new();
        (&mut input)
            .take((max_frame + 1) as u64)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.is_empty() {
            return Ok(());
        }
        if line.len() > max_frame || !line.ends_with('\n') {
            return Err("Oversized or incomplete MCP frame".into());
        }
        let response = match serde_json::from_str(&line) {
            Ok(request) => respond(request),
            Err(_) => Some(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
            ),
        };
        if let Some(response) = response {
            writeln!(output, "{response}")
                .and_then(|_| output.flush())
                .map_err(|e| e.to_string())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::AtomicUsize,
        mpsc::{channel, Sender},
        Mutex,
    };

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn accept_loop_survives_failed_accepts_and_serves_the_next_connection() {
        let (client, server_side) = connected_pair();
        let mut script = vec![
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
            Err(std::io::Error::from(std::io::ErrorKind::Other)),
            Ok(server_side),
        ]
        .into_iter();
        let stop = Arc::new(AtomicBool::new(false));
        let (served, seen) = channel::<()>();
        let served = Mutex::new(served);
        let owner = stop.clone();
        let worker = std::thread::spawn(move || {
            accept_loop(
                || match script.next() {
                    Some(step) => step,
                    None => {
                        std::thread::sleep(Duration::from_millis(1));
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    }
                },
                &owner,
                Arc::new(move |_| {
                    served.lock().unwrap().send(()).unwrap();
                }),
                Duration::from_millis(1),
            )
        });
        seen.recv_timeout(Duration::from_secs(3))
            .expect("the connection after two failed accepts is served");
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        drop(client);
    }

    #[test]
    fn a_connection_over_the_limit_is_told_the_app_is_busy() {
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicUsize::new(0));
        let mut clients = Vec::new();
        let mut accepted = Vec::new();
        for _ in 0..=MAX_CONNECTIONS {
            let (client, server_side) = connected_pair();
            clients.push(client);
            accepted.push(Ok(server_side));
        }
        let mut script = accepted.into_iter();
        let (hold, wait) = (release.clone(), started.clone());
        let owner = stop.clone();
        std::thread::spawn(move || {
            accept_loop(
                || match script.next() {
                    Some(step) => step,
                    None => {
                        std::thread::sleep(Duration::from_millis(1));
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    }
                },
                &owner,
                Arc::new(move |_| {
                    wait.fetch_add(1, Ordering::Relaxed);
                    while !hold.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }),
                Duration::from_millis(1),
            )
        });
        let mut over = clients.pop().unwrap();
        over.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        BufReader::new(&mut over).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), BUSY);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while started.load(Ordering::Relaxed) < MAX_CONNECTIONS {
            assert!(
                std::time::Instant::now() < deadline,
                "held connections never started"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(started.load(Ordering::Relaxed), MAX_CONNECTIONS);
        release.store(true, Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn listener_serves_requests_and_stops_when_dropped() {
        let (hits, received) = channel::<String>();
        let hits: Mutex<Sender<String>> = Mutex::new(hits);
        let listener = Listener::start(move |mut stream| {
            let line = read_request(&stream, 1024).unwrap();
            hits.lock().unwrap().send(line.trim().to_owned()).unwrap();
            writeln!(stream, "pong").unwrap();
        })
        .unwrap();
        let endpoint = listener.endpoint().to_owned();
        let reply = exchange("test", &endpoint, "ping", Duration::from_secs(3), 64).unwrap();
        assert_eq!(reply.trim(), "pong");
        assert_eq!(received.recv().unwrap(), "ping");
        assert!(exchange("test", "10.0.0.1:9", "ping", Duration::from_secs(1), 64).is_err());
        drop(listener);
    }

    #[test]
    fn tokens_compare_whole_values() {
        assert!(tokens_match("abc", "abc"));
        assert!(!tokens_match("abc", "abd"));
        assert!(!tokens_match("abc", "abcd"));
    }

    #[test]
    fn capability_builds_the_same_entry_for_every_provider() {
        const CAPABILITY: Capability = Capability {
            server: "demo",
            env_keys: &["A", "B"],
            subcommand: "demo-mcp",
        };
        let environment = HashMap::from([("A".to_owned(), "1".to_owned())]);
        assert!(!CAPABILITY.configured(&environment));
        let environment = HashMap::from([("A".into(), "1".into()), ("B".into(), "2".into())]);
        assert!(CAPABILITY.configured(&environment));
        assert_eq!(
            CAPABILITY.stdio_server("/bin/app"),
            json!({"type":"stdio","command":"/bin/app","args":["demo-mcp"]})
        );
        let acp = CAPABILITY.acp_server("/bin/app", &environment);
        assert_eq!(acp["name"], "demo");
        assert_eq!(
            acp["env"],
            json!([{"name":"A","value":"1"},{"name":"B","value":"2"}])
        );
        assert!(acp.get("type").is_none());
        let mut command = std::process::Command::new("provider");
        CAPABILITY.configure_codex(&mut command, "/bin/app", &[("extra", json!("x"))]);
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&r#"mcp_servers.demo.env_vars=["A","B"]"#.to_owned()));
        assert!(args.contains(&r#"mcp_servers.demo.extra="x""#.to_owned()));
    }
}
