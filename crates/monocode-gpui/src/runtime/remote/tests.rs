use super::*;
use monocode_core::remote::{Connections, Machine};
use monocode_core::transcript::Role as RowRole;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::atomic::AtomicUsize,
    thread,
    time::Instant,
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "monocode-remote-runtime-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn store(&self) -> Database {
        Database::new(Store::open(&self.0.join("native.db")).unwrap())
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Host {
    client: Arc<Connections>,
    machine: Machine,
    stopped: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
    _directory: Directory,
}
impl Host {
    fn new(mut handler: impl FnMut(Value) -> Option<Value> + Send + 'static) -> Self {
        let directory = Directory::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let done = stopped.clone();
        let server = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        size = value.trim().parse().unwrap();
                    }
                }
                assert!(size <= 4 * 1024 * 1024);
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let payload: Value = serde_json::from_slice(&bytes).unwrap();
                let result = if payload["method"] == "environment.describe" {
                    assert!(
                        payload["params"]["supportedProviders"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("devin"))
                    );
                    Some(
                        json!({"protocolVersion":1,"environmentId":"env","name":"Fixture","providers":["codex"]}),
                    )
                } else {
                    assert_eq!(payload["environmentId"], "env");
                    handler(payload)
                };
                // Dropping a socket after handling a command models a lost HTTP
                // response, so the next attempt must retain its original ID.
                if let Some(result) = result {
                    let body = if result.get("error").is_some() {
                        result
                    } else {
                        json!({"result":result})
                    }
                    .to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                }
            }
        });
        let client = Arc::new(Connections::new(&directory.0));
        let machine = client.connect("".into(), url, "a".repeat(43)).unwrap();
        Self {
            client,
            machine,
            stopped,
            server: Some(server),
            _directory: directory,
        }
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.server.take().unwrap().join().unwrap();
    }
}
fn binding(store: &Database) -> RemoteSession {
    let store = locked(store).unwrap();
    let project = store
        .remember_remote_project("env", &json!({"id":"project","cwd":"/host/repo"}))
        .unwrap();
    let summary = store.create("codex", &project.key).unwrap();
    store.remote_session(summary.id).unwrap().unwrap()
}
fn receipt(command: &Value) -> Value {
    json!({"commandId":command["commandId"],"sessionId":"host-session","revision":1})
}
fn snapshot(status: &str, revision: u64) -> Value {
    json!({"session":{"id":"host-session","harness":"codex","title":"Fixture","model":"codex:fixture","modelSettings":{},"runtimeMode":"supervised","blocks":[{"id":"u","role":"user","text":"Original message"}]},"projectId":"project","revision":revision,"status":status,"runId":"host-run","updatedAt":20})
}
fn receive(rx: &async_channel::Receiver<Update>) -> Update {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match rx.try_recv() {
            Ok(value) => return value,
            Err(async_channel::TryRecvError::Closed) => {
                panic!("Remote worker closed without an update")
            }
            Err(_) => {}
        }
        assert!(
            Instant::now() < deadline,
            "Remote worker did not publish an update"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn lost_create_receipt_retries_original_ids_from_durable_outbox() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.outbox = vec![
        json!({"type":"create","commandId":"create-original"}),
        json!({"type":"send","commandId":"send-original","text":"hello"}),
    ];
    journal(&store, &binding).unwrap();
    let saved = store.clone();
    let desktop_id = binding.summary.id;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let mut creates = 0;
    let host = Host::new(move |request| {
        let command = &request["params"];
        let pending = locked(&saved)
            .unwrap()
            .remote_session(desktop_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            pending.outbox[0]["commandId"], command["commandId"],
            "journal must precede network I/O"
        );
        recorded.lock().unwrap().push(command.clone());
        if command["type"] == "create" {
            creates += 1;
            if creates == 1 {
                return None;
            }
        } else {
            assert_eq!(command["sessionId"], "host-session");
        }
        Some(receipt(command))
    });
    assert!(dispatch_outbox(&host.client, &host.machine.id, &store, &mut binding).is_err());
    assert_eq!(binding.session_id, None);
    let mut restored = locked(&store)
        .unwrap()
        .remote_session(binding.summary.id)
        .unwrap()
        .unwrap();
    dispatch_outbox(&host.client, &host.machine.id, &store, &mut restored).unwrap();
    assert!(restored.outbox.is_empty());
    assert_eq!(restored.session_id.as_deref(), Some("host-session"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[2]["commandId"], "send-original");
}

#[test]
fn mismatched_receipt_never_commits_a_session_or_discards_pending_command() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding
        .outbox
        .push(json!({"type":"create","commandId":"original"}));
    journal(&store, &binding).unwrap();
    let host =
        Host::new(|_| Some(json!({"commandId":"wrong","sessionId":"unrelated","revision":1})));
    assert!(dispatch_outbox(&host.client, &host.machine.id, &store, &mut binding).is_err());
    assert!(binding.session_id.is_none());
    let durable = locked(&store)
        .unwrap()
        .remote_session(binding.summary.id)
        .unwrap()
        .unwrap();
    assert!(durable.session_id.is_none());
    assert_eq!(durable.outbox[0]["commandId"], "original");
}

#[test]
fn attachment_upload_is_bounded_journaled_and_retries_the_same_uuid() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    let file = dir.0.join("image.png");
    std::fs::write(&file, vec![b'x'; HOST_ATTACHMENT_CHUNK_BYTES + 13]).unwrap();
    let (references, uploads) = prepare_attachments(std::slice::from_ref(&file), "send").unwrap();
    let id = references[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "4");
    binding
        .outbox
        .push(json!({"type":"send","commandId":"send","attachments":references}));
    binding.uploads = uploads;
    journal(&store, &binding).unwrap();
    let bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let received = bytes.clone();
    let saved = store.clone();
    let desktop_id = binding.summary.id;
    let mut lost = true;
    let host = Host::new(move |request| {
        assert_eq!(request["method"], "attachments.upload");
        let params = &request["params"];
        let durable = locked(&saved)
            .unwrap()
            .remote_session(desktop_id)
            .unwrap()
            .unwrap();
        assert_eq!(params["id"], durable.uploads[0].id);
        let data = STANDARD.decode(params["data"].as_str().unwrap()).unwrap();
        assert!(data.len() <= HOST_ATTACHMENT_CHUNK_BYTES);
        let offset = params["offset"].as_u64().unwrap() as usize;
        let mut bytes = received.lock().unwrap();
        if offset == bytes.len() {
            bytes.extend_from_slice(&data);
        } else {
            assert_eq!(&bytes[offset..offset + data.len()], data);
        }
        if lost {
            lost = false;
            return None;
        }
        Some(json!({"offset":offset+data.len()}))
    });
    assert!(upload_pending(&host.client, &host.machine.id, &store, &mut binding).is_err());
    assert_eq!(binding.uploads[0].id, id);
    let mut restored = locked(&store)
        .unwrap()
        .remote_session(binding.summary.id)
        .unwrap()
        .unwrap();
    upload_pending(&host.client, &host.machine.id, &store, &mut restored).unwrap();
    assert!(restored.uploads.is_empty());
    assert_eq!(
        bytes.lock().unwrap().len(),
        HOST_ATTACHMENT_CHUNK_BYTES + 13
    );
    let huge = dir.0.join("huge.bin");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(HOST_ATTACHMENT_BYTES as u64 + 1)
        .unwrap();
    assert!(prepare_attachments(&[huge], "too-big").is_err());
    assert!(prepare_attachments(&vec![file; 21], "too-many").is_err());
}

#[test]
fn question_labels_map_to_host_ids_and_resolved_approvals_disappear() {
    let value = json!({"session":{"pendingQuestion":{"requestId":7,"questions":[
        {"id":"q","prompt":"Choose","multiSelect":true,"allowCustom":true,"options":[{"id":"stable-id","label":"Visible label"}]}]},
        "blocks":[{"id":"live","text":"Write file","tool":{"title":"Edit","preview":{"title":"/repo/file"}},"approval":{"requestId":2}},
        {"approval":{"requestId":3,"decided":"allow"}},{"approval":{"requestId":4,"decided":"deny"}},{"approval":{"requestId":5,"decided":"cancelled"}}]}});
    let question = question(&value).unwrap();
    assert_eq!(question.id, "7");
    assert!(question.items[0].multiple);
    let answer = reply(
        &question,
        vec![vec!["Visible label".into(), "custom text".into()]],
    );
    assert_eq!(answer["answers"]["q"], json!(["stable-id"]));
    assert_eq!(answer["custom"]["q"], "custom text");
    let approvals = approvals(&value);
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].id, "2");
    assert_eq!(approvals[0].detail, "/repo/file");
}

#[test]
fn model_ids_and_codex_controls_match_host_wire_schema() {
    assert_eq!(
        host_model("codex", Some("gpt-6.1-sol")).unwrap(),
        "codex:gpt-6.1-sol"
    );
    assert_eq!(
        host_model("opencode", Some("opencode:openai/gpt")).unwrap(),
        "opencode:openai/gpt"
    );
    assert!(host_model("codex", None).is_err());
    let settings = Settings {
        effort: Some("xhigh".into()),
        fast: true,
        service_tier: Some("priority".into()),
        ..Default::default()
    };
    let values = model_settings("codex", &settings);
    assert_eq!(values["reasoningEffort"], "xhigh");
    assert_eq!(values["serviceTier"], "priority");
    assert!(!values.contains_key("effort"));
    assert!(!values.contains_key("fast"));
    let values = model_settings("claude", &settings);
    assert_eq!(values["effort"], "xhigh");
    assert_eq!(values["fast"], "true");
}

#[test]
fn attaching_never_replays_pending_sends_or_stops_a_run_when_receiver_closes() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.session_id = Some("host-session".into());
    binding.outbox.push(json!({"type":"send","commandId":"pending-original","sessionId":"host-session","text":"not yet confirmed"}));
    journal(&store, &binding).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let host = Host::new(move |request| {
        recorded.lock().unwrap().push(request["method"].clone());
        Some(json!({"kind":"snapshot","value":snapshot("running",1)}))
    });
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    };
    let client = host.client.clone();
    let summary = binding.summary.clone();
    let worker_store = store.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            worker_store,
            Arc::new(AtomicBool::new(false)),
            tx,
        )
    });
    let next = receive(&rx);
    assert!(!next.finished());
    assert_eq!(next.rows[0].text, "Original message");
    drop(rx);
    worker.join().unwrap();
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|method| method == "sessions.sync")
    );
    assert_eq!(
        locked(&store)
            .unwrap()
            .remote_session(binding.summary.id)
            .unwrap()
            .unwrap()
            .outbox[0]["commandId"],
        "pending-original"
    );
}

#[test]
fn explicit_stop_is_journaled_once_for_the_observed_run() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.session_id = Some("host-session".into());
    journal(&store, &binding).unwrap();
    let stops = Arc::new(AtomicUsize::new(0));
    let sent = stops.clone();
    let mut polls = 0;
    let host = Host::new(move |request| {
        if request["method"] == "commands.dispatch" {
            let command = &request["params"];
            assert_eq!(command["type"], "cancel");
            assert_eq!(command["runId"], "host-run");
            sent.fetch_add(1, Ordering::Relaxed);
            Some(receipt(command))
        } else {
            polls += 1;
            Some(
                json!({"kind":"snapshot","value":snapshot(if polls<4 {"running"}else{"idle"},polls)}),
            )
        }
    });
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    };
    let client = host.client.clone();
    let summary = binding.summary.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            store,
            Arc::new(AtomicBool::new(true)),
            tx,
        )
    });
    loop {
        if receive(&rx).finished() {
            break;
        }
    }
    worker.join().unwrap();
    assert_eq!(stops.load(Ordering::Relaxed), 1);
}

#[test]
fn a_dropped_poll_does_not_end_the_observed_run() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.session_id = Some("host-session".into());
    journal(&store, &binding).unwrap();
    let mut polls = 0;
    let host = Host::new(move |_| {
        polls += 1;
        // The connection drops for a few polls, as a tunnel does while it
        // comes back; the host's run is untouched by it.
        if (2..=5).contains(&polls) {
            return None;
        }
        Some(json!({"kind":"snapshot","value":snapshot(if polls<8 {"running"}else{"idle"},polls)}))
    });
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    };
    let client = host.client.clone();
    let summary = binding.summary.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            store,
            Arc::new(AtomicBool::new(false)),
            tx,
        )
    });
    let mut reconnecting = false;
    let last = loop {
        let update = receive(&rx);
        reconnecting |= update.status.starts_with("Reconnecting");
        if update.finished() {
            break update;
        }
    };
    worker.join().unwrap();
    assert!(reconnecting, "the dropped polls are shown, not hidden");
    assert_eq!(last.end, Some(End::Ready), "{}", last.status);
}

#[test]
fn the_status_returns_after_a_dropped_poll_even_if_the_host_did_not_change() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.session_id = Some("host-session".into());
    journal(&store, &binding).unwrap();
    let mut polls = 0;
    let host = Host::new(move |_| {
        polls += 1;
        if (2..=3).contains(&polls) {
            return None;
        }
        // The run is quiet: the revision does not move until it ends.
        Some(
            json!({"kind":"snapshot","value":snapshot(if polls<7 {"running"}else{"idle"},if polls<7 {1}else{2})}),
        )
    });
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    };
    let client = host.client.clone();
    let summary = binding.summary.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            store,
            Arc::new(AtomicBool::new(false)),
            tx,
        )
    });
    let mut statuses = Vec::new();
    loop {
        let update = receive(&rx);
        statuses.push(update.status.clone());
        if update.finished() {
            break;
        }
    }
    worker.join().unwrap();
    let dropped = statuses
        .iter()
        .rposition(|status| status.starts_with("Reconnecting"))
        .expect("the dropped polls are shown");
    assert_eq!(
        statuses[dropped + 1],
        "Working…",
        "the first poll back restores the status: {statuses:?}"
    );
}

#[test]
fn only_a_host_that_refuses_the_session_ends_observation() {
    for refused in [
        "Host rejected request: Unknown session",
        "Host returned HTTP 401",
        "Host identity changed. Add this machine again before continuing.",
        "Machine is no longer connected",
    ] {
        assert!(!is_transient(refused), "{refused}");
    }
    for dropped in [
        "Machine is unreachable. Check the host and SSH tunnel, then reconnect.",
        "Host returned HTTP 502",
    ] {
        assert!(is_transient(dropped), "{dropped}");
    }
}

/// This crosses the production Rust client, Node HTTP server, SQLite engine,
/// attachment parser and provider adapter. The fixture provider performs no
/// model requests; only its local JSON-lines protocol is exercised.
#[cfg(unix)]
#[test]
#[ignore = "requires npm run host:build and loopback networking"]
fn built_node_host_round_trip_preserves_native_wire_commands() {
    use std::{
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };
    let directory = Directory::new();
    let cli = std::env::var_os("MONOCODE_TEST_HOST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/host/monocode-host.mjs")
        });
    assert!(cli.is_file(), "Run npm run host:build first");
    let node = std::env::var("MONOCODE_TEST_NODE").unwrap_or_else(|_| "node".into());
    let bin = directory.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let provider = bin.join("codex");
    std::fs::write(&provider,r#"#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const send = value => process.stdout.write(JSON.stringify(value) + '\n');
if (process.argv.includes('--version')) { console.log('codex fixture'); process.exit(0); }
require('node:readline').createInterface({input:process.stdin}).on('line', line => {
  const request = JSON.parse(line);
  if (request.id == null) return;
  if (request.method === 'initialize') send({id:request.id,result:{}});
  else if (request.method === 'account/read') send({id:request.id,result:{account:{type:'fixture'},requiresOpenaiAuth:false}});
  else if (request.method === 'model/list') send({id:request.id,result:{data:[{model:'fixture-model',displayName:'Fixture',supportedReasoningEfforts:[{reasoningEffort:'high'}]}],nextCursor:null}});
  else if (request.method === 'thread/start' || request.method === 'thread/resume') send({id:request.id,result:{thread:{id:'fixture-thread'}}});
  else if (request.method === 'turn/start') {
    fs.appendFileSync(path.join(__dirname,'calls.log'),JSON.stringify(request.params)+'\n');
    send({id:request.id,result:{turn:{id:'fixture-turn'}}});
    setTimeout(() => {
      send({method:'item/agentMessage/delta',params:{threadId:'fixture-thread',turnId:'fixture-turn',itemId:'message',delta:'Native fixture completed'}});
      send({method:'turn/completed',params:{threadId:'fixture-thread',turn:{id:'fixture-turn',status:'completed'}}});
    },30);
  } else send({id:request.id,result:{}});
});
"#).unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let data = directory.0.join("host");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let log_path = directory.0.join("host.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let fake_path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = Command::new(&node)
        .arg(&cli)
        .args(["serve", "--data-dir"])
        .arg(&data)
        .args(["--port", &port.to_string()])
        .env("PATH", fake_path)
        .env("NODE_OPTIONS", "--no-experimental-webstorage")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    struct RunningHost {
        child: std::process::Child,
        node: String,
        cli: PathBuf,
        data: PathBuf,
    }
    impl Drop for RunningHost {
        fn drop(&mut self) {
            let _ = Command::new(&self.node)
                .arg(&self.cli)
                .args(["stop", "--data-dir"])
                .arg(&self.data)
                .env("NODE_OPTIONS", "--no-experimental-webstorage")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    let mut host = RunningHost {
        child,
        node: node.clone(),
        cli: cli.clone(),
        data: data.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(12);
    while !data.join("running.json").is_file() {
        assert!(
            host.child.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        assert!(
            Instant::now() < deadline,
            "Host startup timed out: {}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let pair = Command::new(&node)
        .arg(&cli)
        .args(["pair", "--name", "Native fixture", "--json", "--data-dir"])
        .arg(&data)
        .env("NODE_OPTIONS", "--no-experimental-webstorage")
        .output()
        .unwrap();
    assert!(
        pair.status.success(),
        "{}",
        String::from_utf8_lossy(&pair.stderr)
    );
    let pair: Value = serde_json::from_slice(&pair.stdout).unwrap();
    let client = Arc::new(Connections::new(directory.0.join("connections")));
    let machine = client
        .connect(
            "Fixture".into(),
            format!("http://127.0.0.1:{port}"),
            pair["token"].as_str().unwrap().into(),
        )
        .unwrap();
    let repo = directory.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let opened = client
        .request(&machine.id, "projects.open", json!({"cwd":repo}))
        .unwrap();
    let store = directory.store();
    let project = locked(&store)
        .unwrap()
        .remember_remote_project(&machine.environment_id, &opened)
        .unwrap();
    let summary = locked(&store)
        .unwrap()
        .create("codex", &project.key)
        .unwrap();
    let attachment = directory.0.join("empty.txt");
    std::fs::write(&attachment, []).unwrap();
    let settings = Settings {
        model: Some("codex:fixture-model".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    let attachments = TurnRequest {
        attachments: vec![attachment],
        ..Default::default()
    };
    let run_action = |settings: Settings, turn: TurnRequest, text: &str| {
        let (tx, rx) = async_channel::unbounded();
        let (_controls_tx, controls) = std::sync::mpsc::channel();
        let worker_client = client.clone();
        let worker_store = store.clone();
        let worker_summary = summary.clone();
        let text = text.to_owned();
        let worker = thread::spawn(move || {
            run_with_client(
                worker_client,
                worker_summary,
                text,
                settings,
                turn,
                controls,
                worker_store,
                Arc::new(AtomicBool::new(false)),
                tx,
            )
        });
        let mut rows = Vec::new();
        loop {
            let mut update = receive(&rx);
            let finished = update.finished();
            if !update.rows.is_empty() {
                rows = std::mem::take(&mut update.rows);
            }
            if finished {
                assert_eq!(update.status, "Ready");
                break;
            }
        }
        worker.join().unwrap();
        rows
    };
    let rows = run_action(settings, attachments, "Hello fixture");
    assert!(
        rows.iter()
            .any(|row| row.role == RowRole::Assistant
                && row.text.contains("Native fixture completed"))
    );
    let binding = locked(&store)
        .unwrap()
        .remote_session(summary.id)
        .unwrap()
        .unwrap();
    assert!(binding.outbox.is_empty() && binding.uploads.is_empty());
    let session_id = binding.session_id.as_deref().unwrap();
    let snapshot = client.load_session(&machine.id, session_id).unwrap();
    assert_eq!(
        snapshot["session"]["modelSettings"]["reasoningEffort"],
        "high"
    );
    assert_eq!(
        snapshot["session"]["blocks"][0]["attachments"][0]["size"],
        0
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(
        calls
            .lines()
            .any(|line| serde_json::from_str::<Value>(line).unwrap()["effort"] == "high")
    );
    let draft = Settings {
        model: Some("codex:fixture-model".into()),
        ..Default::default()
    };
    let keep = TurnRequest {
        remote_action: Some(json!({"type":"draft"})),
        ..Default::default()
    };
    run_action(draft, keep, "Keep this draft");
    let snapshot = client.load_session(&machine.id, session_id).unwrap();
    let draft = snapshot["session"]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["draft"] == true)
        .unwrap();
    let remove = Settings {
        model: Some("codex:fixture-model".into()),
        ..Default::default()
    };
    let removal = TurnRequest {
        remote_action: Some(json!({"type":"removeDraft","draftBlockId":draft["id"]})),
        ..Default::default()
    };
    run_action(remove, removal, "");
    let snapshot = client.load_session(&machine.id, session_id).unwrap();
    assert!(
        !snapshot["session"]["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["draft"] == true)
    );
}

#[test]
fn definite_rejection_clears_dependent_commands_but_keeps_original_prompt_for_recovery() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.outbox = vec![
        json!({"type":"configure","commandId":"configuration","sessionId":"host-session"}),
        json!({"type":"send","commandId":"send-original","text":"recover this prompt"}),
    ];
    binding.session_id = Some("host-session".into());
    journal(&store, &binding).unwrap();
    let host = Host::new(|_| Some(json!({"error":"Invalid model"})));
    assert!(
        dispatch_outbox(&host.client, &host.machine.id, &store, &mut binding)
            .unwrap_err()
            .starts_with("Host rejected request:")
    );
    assert!(binding.outbox.is_empty() && binding.uploads.is_empty());
    let durable = locked(&store)
        .unwrap()
        .remote_session(binding.summary.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        durable.rejected.unwrap()["commands"][1]["text"],
        "recover this prompt"
    );
}

#[test]
fn ambiguous_legacy_requests_block_direct_send_and_retry_before_transport() {
    let dir = Directory::new();
    let store = dir.store();
    let mut binding = binding(&store);
    binding.rejected = Some(json!({"legacyRecovery":true,"error":"Recover the original request"}));
    binding.outbox = vec![json!({"type":"create","commandId":"original-create"})];
    journal(&store, &binding).unwrap();
    let client = Arc::new(monocode_core::remote::Connections::new(&dir.0));
    for action in ["send", "retry"] {
        let (tx, rx) = async_channel::unbounded();
        let (_controls_tx, controls) = std::sync::mpsc::channel();
        run_with_client(
            client.clone(),
            binding.summary.clone(),
            "new message".into(),
            Settings::default(),
            TurnRequest {
                remote_action: Some(json!({"type":action})),
                ..Default::default()
            },
            controls,
            store.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
        );
        let result = receive(&rx);
        assert!(result.finished());
        assert_eq!(result.status, "Recover the original request");
        assert_eq!(
            locked(&store)
                .unwrap()
                .remote_session(binding.summary.id)
                .unwrap()
                .unwrap()
                .outbox,
            binding.outbox
        );
    }
}

#[test]
fn host_context_and_latest_turn_metrics_use_actual_session_fields() {
    let value = json!({"session":{"context":{"used":1200,"window":128000},"blocks":[
        {"role":"user","turnMetrics":{"inputTokens":1}},
        {"role":"user","turnMetrics":{"inputTokens":100,"outputTokens":25,"cacheReadTokens":80,"cacheWriteTokens":10,"cacheHitPercent":80.0}},
        {"role":"assistant","turnMetrics":{"inputTokens":999}},
        {"role":"user","draft":true,"turnMetrics":{"inputTokens":999}}
    ]}});
    let (context, metrics) = accounting(&value);
    assert_eq!(
        context,
        Some(monocode_core::context::Usage {
            used: 1200,
            window: Some(128000),
            cache_ttl_ms: None,
            cost_total_usd: None,
            compaction_window: None,
        })
    );
    let metrics = metrics.unwrap();
    assert_eq!(metrics.input_tokens, 100);
    assert_eq!(metrics.output_tokens, 25);
    assert_eq!(metrics.cache_read_tokens, 80);
    assert_eq!(metrics.cache_hit_percent, Some(80.0));
    let value = json!({"session":{"context":{"used":0},"blocks":[{"role":"user"}]}});
    let (context, metrics) = accounting(&value);
    assert_eq!(context.unwrap().window, None);
    assert!(metrics.is_none());
}

#[test]
fn observer_reports_a_host_title_change_once_and_never_writes_it_back() {
    let dir = Directory::new();
    let store = dir.store();
    let mut bound = binding(&store);
    bound.session_id = Some("host-session".into());
    bound.summary.title = "Fixture".into();
    journal(&store, &bound).unwrap();
    let methods = Arc::new(Mutex::new(Vec::new()));
    let recorded = methods.clone();
    let mut polls = 0;
    let host = Host::new(move |request| {
        recorded.lock().unwrap().push(request["method"].clone());
        polls += 1;
        let mut value = snapshot(if polls < 4 { "running" } else { "idle" }, polls);
        if polls > 1 {
            value["session"]["title"] = json!("Named by the host");
        }
        Some(json!({"kind":"snapshot","value":value}))
    });
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    };
    let client = host.client.clone();
    let summary = bound.summary.clone();
    let saved = store.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            saved,
            Arc::new(AtomicBool::new(false)),
            tx,
        )
    });
    let mut titles = Vec::new();
    loop {
        let next = receive(&rx);
        titles.push(next.title.clone());
        if next.finished() {
            break;
        }
    }
    worker.join().unwrap();
    assert_eq!(
        titles,
        [None, Some("Named by the host".to_owned()), None, None],
        "only the tick where the host title changed carries it"
    );
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .all(|method| method == "sessions.sync")
    );
    assert_eq!(
        locked(&store)
            .unwrap()
            .remote_session(bound.summary.id)
            .unwrap()
            .unwrap()
            .summary
            .title,
        "Named by the host"
    );
}

fn observe(
    host: &Host,
    store: &Database,
    summary: monocode_core::store::Session,
    turn: TurnRequest,
    cancel: bool,
) -> Vec<Update> {
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let client = host.client.clone();
    let worker_store = store.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            turn,
            controls,
            worker_store,
            Arc::new(AtomicBool::new(cancel)),
            tx,
        )
    });
    let mut updates = Vec::new();
    loop {
        let next = receive(&rx);
        let finished = next.finished();
        updates.push(next);
        if finished {
            break;
        }
    }
    worker.join().unwrap();
    updates
}
fn attach() -> TurnRequest {
    TurnRequest {
        remote_action: Some(json!({"type":"attach"})),
        ..Default::default()
    }
}
fn bound_session(store: &Database) -> RemoteSession {
    let mut bound = binding(store);
    bound.session_id = Some("host-session".into());
    journal(store, &bound).unwrap();
    bound
}
fn with_blocks(mut value: Value, blocks: usize) -> Value {
    value["session"]["blocks"] = json!(
        (0..blocks)
            .map(|ix| json!({"id":format!("u{ix}"),"role":"user","text":format!("Message {ix}")}))
            .collect::<Vec<_>>()
    );
    value
}

#[test]
fn polls_that_find_the_same_revision_publish_and_store_nothing() {
    let dir = Directory::new();
    let store = dir.store();
    let bound = bound_session(&store);
    let mut polls = 0;
    let host = Host::new(move |_| {
        polls += 1;
        // Three polls of one running revision, then the turn ends.
        Some(if polls < 4 {
            json!({"kind":"snapshot","value":snapshot("running",1)})
        } else {
            json!({"kind":"snapshot","value":snapshot("idle",2)})
        })
    });
    let updates = observe(&host, &store, bound.summary.clone(), attach(), false);
    assert_eq!(
        updates
            .iter()
            .map(|u| u.status.as_str())
            .collect::<Vec<_>>(),
        ["Working…", "Ready"],
        "the quiet polls told the view nothing"
    );
}

#[test]
fn a_run_the_host_has_accepted_but_not_started_is_waited_for() {
    let dir = Directory::new();
    let store = dir.store();
    let mut bound = bound_session(&store);
    bound
        .outbox
        .push(json!({"type":"send","commandId":"queued","sessionId":"host-session","text":"go"}));
    journal(&store, &bound).unwrap();
    let mut polls = 0;
    let host = Host::new(move |request| {
        if request["method"] == "commands.dispatch" {
            let command = &request["params"];
            return Some(
                json!({"commandId":command["commandId"],"sessionId":"host-session","revision":2}),
            );
        }
        polls += 1;
        // The host still shows the revision from before the command.
        Some(match polls {
            1 | 2 => json!({"kind":"snapshot","value":snapshot("idle",1)}),
            3 => json!({"kind":"snapshot","value":snapshot("running",2)}),
            _ => json!({"kind":"snapshot","value":snapshot("idle",3)}),
        })
    });
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"retry"})),
        ..Default::default()
    };
    let updates = observe(&host, &store, bound.summary.clone(), turn, false);
    let finished = updates.iter().position(Update::finished).unwrap();
    assert_eq!(finished, updates.len() - 1);
    assert!(
        updates[..finished].iter().all(|u| u.status == "Working…"),
        "the turn was reported over before the run began"
    );
    assert!(updates.len() >= 4, "{} updates", updates.len());
}

fn host_that_accepts_but_never_starts(store: &Database) -> (Host, monocode_core::store::Session) {
    let mut bound = bound_session(store);
    bound
        .outbox
        .push(json!({"type":"send","commandId":"queued","sessionId":"host-session","text":"go"}));
    journal(store, &bound).unwrap();
    let host = Host::new(move |request| {
        if request["method"] == "commands.dispatch" {
            let command = &request["params"];
            return Some(
                json!({"commandId":command["commandId"],"sessionId":"host-session","revision":2}),
            );
        }
        Some(json!({"kind":"snapshot","value":snapshot("idle",1)}))
    });
    (host, bound.summary)
}

#[test]
fn stop_before_an_accepted_run_starts_ends_the_turn() {
    let dir = Directory::new();
    let store = dir.store();
    let (host, summary) = host_that_accepts_but_never_starts(&store);
    let (tx, rx) = async_channel::unbounded();
    let (_controls_tx, controls) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let client = host.client.clone();
    let worker_store = store.clone();
    let worker_cancel = cancel.clone();
    let worker = thread::spawn(move || {
        run_with_client(
            client,
            summary,
            String::new(),
            Settings::default(),
            TurnRequest {
                remote_action: Some(json!({"type":"retry"})),
                ..Default::default()
            },
            controls,
            worker_store,
            worker_cancel,
            tx,
        )
    });
    let first = receive(&rx);
    assert!(!first.finished());
    cancel.store(true, Ordering::Relaxed);
    let mut last = first;
    while !last.finished() {
        last = receive(&rx);
    }
    assert_eq!(last.status, "Ready");
    worker.join().unwrap();
}

#[test]
fn a_run_that_never_starts_ends_the_turn_after_the_wait() {
    let dir = Directory::new();
    let store = dir.store();
    let (host, summary) = host_that_accepts_but_never_starts(&store);
    let turn = TurnRequest {
        remote_action: Some(json!({"type":"retry"})),
        ..Default::default()
    };
    let updates = observe(&host, &store, summary, turn, false);
    assert_eq!(updates.last().unwrap().status, "Ready");
}

#[test]
fn rows_the_host_removes_during_a_run_are_dropped_from_the_view() {
    let dir = Directory::new();
    let store = dir.store();
    let bound = bound_session(&store);
    let mut polls = 0;
    let host = Host::new(move |_| {
        polls += 1;
        let value = match polls {
            1 => with_blocks(snapshot("running", 1), 3),
            2 => with_blocks(snapshot("running", 2), 2),
            _ => with_blocks(snapshot("idle", 3), 2),
        };
        Some(json!({"kind":"snapshot","value":value}))
    });
    let updates = observe(&host, &store, bound.summary.clone(), attach(), false);
    let shown = |blocks| {
        monocode_core::store::Store::project_remote_snapshot(
            &with_blocks(snapshot("idle", 1), blocks),
            "env",
            Some("host-session"),
        )
        .unwrap()
        .0
        .rows
        .len()
    };
    let (before, after) = (shown(3), shown(2));
    assert!(after < before);
    assert_eq!(updates[0].truncate, None);
    assert_eq!(updates[0].rows.len(), before);
    assert_eq!(updates[1].truncate, Some(after));
    assert!(updates[2..].iter().all(|u| u.truncate.is_none()));
}

#[test]
fn attachments_from_one_remote_conversation_load_it_once() {
    let mut value = snapshot("idle", 1);
    value["session"]["blocks"][0]["attachments"] = json!([
        {"id":"a1","name":"a.png","size":3,"mimeType":"image/png","kind":"image"},
        {"id":"a2","name":"b.png","size":4,"mimeType":"image/png","kind":"image"},
    ]);
    let mut qualified = value.clone();
    monocode_core::remote::attachments::qualify_snapshot(&mut qualified, "env", "host-session");
    let sources: Vec<PathBuf> = (0..2)
        .map(|ix| {
            PathBuf::from(
                qualified["session"]["blocks"][0]["attachments"][ix]["path"]
                    .as_str()
                    .unwrap(),
            )
        })
        .collect();
    let loads = Arc::new(AtomicUsize::new(0));
    let counted = loads.clone();
    let host = Host::new(move |_| {
        counted.fetch_add(1, Ordering::Relaxed);
        Some(json!({"kind":"snapshot","value":value}))
    });
    let (references, uploads) =
        prepare_for_session(&host.client, &host.machine.id, "env", &sources, "send").unwrap();
    assert_eq!(references.len(), 2);
    assert!(uploads.is_empty(), "the host already has both");
    assert_eq!(loads.load(Ordering::Relaxed), 1);
}

#[test]
fn an_app_launch_is_refused_until_its_machine_offers_the_harness() {
    let host = Host::new(|_| None);
    let project = monocode_core::util::paths::remote_path("env", "/host/repo");
    check_launch(&host.client, &project, "codex").unwrap();
    let missing = check_launch(&host.client, &project, "claude").unwrap_err();
    assert!(missing.contains("claude is not installed"), "{missing}");
    let elsewhere = monocode_core::util::paths::remote_path("other-machine", "/host/repo");
    let offline = check_launch(&host.client, &elsewhere, "codex").unwrap_err();
    assert!(offline.contains("Reconnect"), "{offline}");
    assert!(check_launch(&host.client, "/local/repo", "codex").is_err());
}

/// A remote session prepared as `sessions.start` leaves an app launch.
fn launch(store: &Database, prompt: &str) -> i64 {
    let id = binding(store).summary.id;
    let db = locked(store).unwrap();
    let settings = Settings {
        model: Some("fixture".into()),
        ..Default::default()
    };
    db.configure_agent(id, "codex", &settings).unwrap();
    db.prepare_app_prompt(id, "request", prompt, false).unwrap();
    id
}
fn sends(requests: &Mutex<Vec<Value>>) -> Vec<Value> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "send")
        .cloned()
        .collect()
}
fn abandon(store: &Database, id: i64) -> bool {
    // Abandoning says nothing ran there only when it ends a never-sent launch.
    end_app_launch(store, id).unwrap() == Some(LaunchEnd::NeverSent)
}

/// Review finding 1: a confirmed `create` is not a started launch. The
/// first turn's `send` is still owed to the host, and is offered again.
#[test]
fn a_launch_whose_create_was_confirmed_still_sends_its_first_turn() {
    let dir = Directory::new();
    let store = dir.store();
    let id = launch(&store, "Run hostname");
    let lose_sends = Arc::new(AtomicBool::new(true));
    let losing = lose_sends.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let host = Host::new(move |request| {
        let command = request["params"].clone();
        recorded.lock().unwrap().push(command.clone());
        if command["type"] == "send" && losing.load(Ordering::Relaxed) {
            return None;
        }
        Some(receipt(&command))
    });
    assert!(send_app_launch(&host.client, &store, id).is_err());
    let durable = locked(&store).unwrap().remote_session(id).unwrap().unwrap();
    assert_eq!(durable.session_id.as_deref(), Some("host-session"));
    assert_eq!(durable.outbox.len(), 1, "{:?}", durable.outbox);
    let lost = sends(&requests);
    assert_eq!(lost.len(), LAUNCH_ATTEMPTS);
    // Still owed: startup and the Mono's watch find it.
    assert_eq!(
        locked(&store)
            .unwrap()
            .pending_remote_app_launches()
            .unwrap(),
        vec![id]
    );
    lose_sends.store(false, Ordering::Relaxed);
    send_app_launch(&host.client, &store, id).unwrap();
    let durable = locked(&store).unwrap().remote_session(id).unwrap().unwrap();
    assert!(durable.outbox.is_empty(), "{:?}", durable.outbox);
    let sent = sends(&requests);
    assert_eq!(sent.len(), LAUNCH_ATTEMPTS + 1);
    assert!(sent.iter().all(|c| c["commandId"] == lost[0]["commandId"]));
    assert!(
        locked(&store)
            .unwrap()
            .pending_remote_app_launches()
            .unwrap()
            .is_empty()
    );
    // Confirmed: a later pass sends nothing.
    assert!(!send_app_launch(&host.client, &store, id).unwrap());
    assert_eq!(sends(&requests).len(), LAUNCH_ATTEMPTS + 1);
}

/// Review finding 2: abandoning a launch while a sender waits for the host
/// must not leave that sender free to send it afterwards.
#[test]
fn a_launch_is_not_abandoned_under_a_sender_that_is_still_waiting_for_its_host() {
    let dir = Directory::new();
    let store = dir.store();
    let id = launch(&store, "Run hostname");
    let (seen, create_seen) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let host = Host::new(move |request| {
        let command = request["params"].clone();
        recorded.lock().unwrap().push(command.clone());
        if command["type"] == "create" {
            let _ = seen.send(());
            let _ = released.recv_timeout(Duration::from_secs(5));
        }
        Some(receipt(&command))
    });
    let sender = {
        let (client, store) = (host.client.clone(), store.clone());
        thread::spawn(move || send_app_launch(&client, &store, id))
    };
    create_seen.recv_timeout(Duration::from_secs(5)).unwrap();
    let abandoner = {
        let store = store.clone();
        thread::spawn(move || abandon(&store, id))
    };
    thread::sleep(Duration::from_millis(100));
    release.send(()).unwrap();
    let sent = sender.join().unwrap();
    let abandoned = abandoner.join().unwrap();
    // Whatever the order, "nothing ran, and it will not be sent again" must
    // be true when it is said.
    if abandoned {
        assert!(sends(&requests).is_empty(), "abandoned, then sent");
    } else {
        assert!(sent.unwrap());
        assert_eq!(sends(&requests).len(), 1);
    }
    assert!(!send_app_launch(&host.client, &store, id).unwrap());
    let durable = locked(&store).unwrap().remote_session(id).unwrap().unwrap();
    assert!(durable.outbox.is_empty() || !abandoned);
}

/// Review finding 3: a launch whose commands were journaled, but never
/// confirmed, before the app quit is still owed to its host at startup.
#[test]
fn startup_finds_a_launch_journaled_but_never_confirmed() {
    let dir = Directory::new();
    let store = dir.store();
    let id = launch(&store, "Run hostname");
    let host = Host::new(|_| None);
    assert!(send_app_launch(&host.client, &store, id).is_err());
    let durable = locked(&store).unwrap().remote_session(id).unwrap().unwrap();
    assert_eq!(durable.outbox.len(), 2);
    assert_eq!(
        locked(&store)
            .unwrap()
            .pending_remote_app_launches()
            .unwrap(),
        vec![id]
    );
}

/// Review finding 2: a deadline is not proof that nothing ran. A launch that
/// was offered and never confirmed ends as unconfirmed: nothing offers it
/// again, and its commands stay journaled for an explicit Retry.
#[test]
fn an_offered_launch_its_host_never_confirmed_ends_as_unconfirmed() {
    let dir = Directory::new();
    let store = dir.store();
    let id = launch(&store, "Run hostname");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let host = Host::new(move |request| {
        recorded.lock().unwrap().push(request["params"].clone());
        None
    });
    assert!(send_app_launch(&host.client, &store, id).is_err());
    assert_eq!(
        end_app_launch(&store, id).unwrap(),
        Some(LaunchEnd::Unconfirmed)
    );
    let durable = locked(&store).unwrap().remote_session(id).unwrap().unwrap();
    assert!(durable.launch.is_none());
    assert_eq!(durable.outbox.len(), 2, "kept for Retry");
    let offered = requests.lock().unwrap().len();
    assert!(!send_app_launch(&host.client, &store, id).unwrap());
    assert_eq!(requests.lock().unwrap().len(), offered);
    assert!(
        locked(&store)
            .unwrap()
            .pending_remote_app_launches()
            .unwrap()
            .is_empty()
    );
    // Ending it twice changes nothing.
    assert_eq!(end_app_launch(&store, id).unwrap(), None);
}

/// A launch whose machine could not be reached ends as never sent, and one
/// its host refused ends as refused; neither is offered again.
#[test]
fn a_launch_never_sent_or_refused_says_so_when_it_ends() {
    let dir = Directory::new();
    let store = dir.store();
    let never = launch(&store, "Run hostname");
    // Not reachable: no machine is connected to this store's client.
    let offline = Arc::new(Connections::new(dir.0.join("offline")));
    assert!(send_app_launch(&offline, &store, never).is_err());
    assert_eq!(
        end_app_launch(&store, never).unwrap(),
        Some(LaunchEnd::NeverSent)
    );
    let durable = locked(&store)
        .unwrap()
        .remote_session(never)
        .unwrap()
        .unwrap();
    assert!(durable.outbox.is_empty() && durable.launch.is_none());

    let dir = Directory::new();
    let store = dir.store();
    let refused = launch(&store, "Run hostname");
    let host = Host::new(|request| {
        let command = &request["params"];
        if command["type"] == "send" {
            return Some(json!({"error":"Invalid prompt"}));
        }
        Some(receipt(command))
    });
    let error = send_app_launch(&host.client, &store, refused).unwrap_err();
    assert!(error.starts_with("Host rejected request:"), "{error}");
    assert!(matches!(
        end_app_launch(&store, refused).unwrap(),
        Some(LaunchEnd::Refused(error)) if error.contains("Invalid prompt")
    ));
    assert!(!send_app_launch(&host.client, &store, refused).unwrap());
}
