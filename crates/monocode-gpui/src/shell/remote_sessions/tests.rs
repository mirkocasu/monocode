//! A title the host changes reaches open remote views, busy or not, and is never sent back.
use crate::{
    shell::Shell,
    store::{Database, locked},
    workspace::Workspace,
};
use gpui::Context;
use gpui::TestAppContext;
use gpui::prelude::*;
use monocode_core::store::Store;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex, atomic::Ordering};

#[derive(Default)]
struct HostState {
    rows: Vec<Value>,
    requests: Vec<Value>,
    refusing: bool,
    refusing_updates: bool,
    /// Updates taken but not yet in the rows a listing reads.
    held: Option<Vec<Value>>,
}

impl HostState {
    fn apply(&mut self, update: &Value) {
        for row in &mut self.rows {
            if row["id"] == update["sessionId"] {
                for key in ["title", "pinned"] {
                    if let Some(value) = update.get(key) {
                        row[key] = value.clone();
                    }
                }
            }
        }
    }
}

struct FakeHost {
    client: Arc<monocode_core::remote::Connections>,
    environment: String,
    state: Arc<Mutex<HostState>>,
    stop: Arc<AtomicBool>,
    address: std::net::SocketAddr,
    server: Option<std::thread::JoinHandle<()>>,
    directory: std::path::PathBuf,
}

fn host_row(id: &str, title: &str) -> Value {
    json!({"id":id,"title":title,"harness":"codex","model":"codex:test","cwd":"/host/ws","updatedAt":1000,
        "status":"idle","archived":false,"pinned":false,"hasMessages":true})
}

impl FakeHost {
    /// Serves the project list only; every request is recorded.
    fn new(rows: Vec<Value>) -> Self {
        use std::io::{BufRead, Read, Write};
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // The clock ticks in microseconds here; parallel hosts need a distinct identity.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let environment = format!("remote-title-{}-{nonce}-{serial}", std::process::id());
        let directory = std::env::temp_dir().join(&environment);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let state = Arc::new(Mutex::new(HostState {
            rows,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (served, done, env) = (state.clone(), stop.clone(), environment.clone());
        let server = std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let (mut stream, _) = listener.accept().expect("host accept");
                if done.load(Ordering::Relaxed) {
                    break;
                }
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let mut state = served.lock().unwrap();
                state.requests.push(request.clone());
                let body = match request["method"].as_str().unwrap_or_default() {
                    "environment.describe" => {
                        json!({"result":{"protocolVersion":1,"environmentId":env,
                        "name":"Fake","providers":["codex"],"capabilities":["sessions.sync"]}})
                    }
                    "sessions.list" if state.refusing => json!({"error":"The host is busy"}),
                    "sessions.list" => json!({"result":state.rows.clone()}),
                    "sessions.update" if state.refusing_updates => {
                        json!({"error":"The host is read-only"})
                    }
                    "sessions.update" => {
                        let update = request["params"].clone();
                        match &mut state.held {
                            Some(held) => held.push(update),
                            None => state.apply(&update),
                        }
                        json!({"result":{}})
                    }
                    other => json!({"error":format!("not served: {other}")}),
                }
                .to_string();
                drop(state);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                     Content-Type: application/json\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let client = Arc::new(monocode_core::remote::Connections::new(&directory));
        client.connect(String::new(), url, "a".repeat(43)).unwrap();
        Self {
            client,
            environment,
            state,
            stop,
            address,
            server: Some(server),
            directory,
        }
    }
    fn set(&self, id: &str, key: &str, value: Value) {
        for row in &mut self.state.lock().unwrap().rows {
            if row["id"] == id {
                row[key] = value.clone();
            }
        }
    }
    fn refuse_lists(&self, refusing: bool) {
        self.state.lock().unwrap().refusing = refusing;
    }
    fn refuse_updates(&self) {
        self.state.lock().unwrap().refusing_updates = true;
    }
    /// Takes updates without listing them yet, like a listing read just
    /// before the host took them.
    fn hold_updates(&self) {
        self.state.lock().unwrap().held = Some(Vec::new());
    }
    fn release_updates(&self) {
        let mut state = self.state.lock().unwrap();
        for update in state.held.take().unwrap_or_default() {
            state.apply(&update);
        }
    }
    fn sent(&self, method: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r["method"] == method)
            .count()
    }
}
impl Drop for FakeHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblocks the server thread's pending accept.
        let _ = std::net::TcpStream::connect(self.address);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct Ui {
    window: gpui::WindowHandle<Shell>,
    chat: i64,
}

/// A Shell over one host conversation, open in a background tab of its project.
fn open(cx: &mut TestAppContext, host: &FakeHost) -> Ui {
    let store = Store::open(std::path::Path::new(":memory:")).unwrap();
    let project = store
        .remember_remote_project(
            &host.environment,
            &json!({"id":"p","cwd":"/host/ws","name":"WS"}),
        )
        .unwrap();
    let values = host.state.lock().unwrap().rows.clone();
    let chat = store
        .register_remote_summary(&project, &values[0])
        .unwrap()
        .id;
    // The active tab is a local chat: an active remote chat would load through the
    // process-wide connections instead of this host.
    let local = store.create("codex", "/work/local").unwrap().id;
    let summaries = store.sessions().unwrap();
    let mut state = Workspace::default();
    state.add_project("/work/local");
    state.add_project(&project.key);
    state.open(chat);
    state.open(local);
    let saved = serde_json::to_string(&state).unwrap();
    let store = Database::new(store);
    let client = host.client.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| {
                let mut shell = Shell::new(
                    store,
                    summaries,
                    project.key.clone(),
                    Some(saved),
                    window,
                    cx,
                );
                shell.remote = client;
                shell.workspace.project = project.key;
                shell.ensure_session(chat, cx);
                shell
            })
        })
        .unwrap()
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    let ui = Ui { window, chat };
    wait(cx, |cx| read(&ui, cx, |s, _| s.sessions.is_live(chat)));
    ui
}

fn read<R>(
    ui: &Ui,
    cx: &mut TestAppContext,
    f: impl FnOnce(&mut Shell, &mut Context<Shell>) -> R,
) -> R {
    ui.window.update(cx, |shell, _, cx| f(shell, cx)).unwrap()
}

/// A failed condition panics rather than hanging the suite.
fn wait(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    cx.run_until_parked();
    assert!(done(cx), "condition not reached");
}

fn refresh(ui: &Ui, cx: &mut TestAppContext) {
    let requests = read(ui, cx, |shell, _| shell.remote_refreshing);
    assert!(!requests, "a refresh is already in flight");
    read(ui, cx, |shell, cx| shell.refresh_remote_projects(cx));
    wait(cx, |cx| !read(ui, cx, |shell, _| shell.remote_refreshing));
}

/// Every title surface the shell derives from the live view.
fn surfaces(ui: &Ui, cx: &mut TestAppContext) -> [String; 3] {
    read(ui, cx, |shell, cx| {
        let tab = shell.workspace.tab_of(ui.chat).expect("open tab");
        let metadata = shell
            .session_metadata(ui.chat, cx)
            .expect("remote chat metadata");
        [
            metadata.summary.title.to_string(),
            metadata.display_title(),
            shell.tab_copy(tab, cx).headline,
        ]
    })
}

fn set_busy(ui: &Ui, cx: &mut TestAppContext, busy: bool) {
    read(ui, cx, |shell, cx| {
        shell.sessions[&ui.chat].update(cx, |view, _| {
            view.set_busy_for_test(busy);
            // A running turn owns these; an index must not rewind them.
            view.summary_mut().updated_at = 5555;
        });
    });
}

#[gpui::test]
fn a_host_title_in_a_refresh_reaches_a_busy_view_without_a_rename(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    assert_eq!(surfaces(&ui, cx), ["New chat"; 3]);
    set_busy(&ui, cx, true);
    host.set("chat", "title", json!("Named by the host"));
    host.set("chat", "updatedAt", json!(9000));
    refresh(&ui, cx);
    assert_eq!(surfaces(&ui, cx), ["Named by the host"; 3]);
    read(&ui, cx, |shell, cx| {
        let view = shell.sessions[&ui.chat].read(cx);
        assert!(view.is_busy(), "the title must not end the running turn");
        assert_eq!(
            view.summary().updated_at,
            5555,
            "turn-owned fields are kept"
        );
        assert_eq!(view.display_title(), "Named by the host");
    });
    // The turn ending does not need another index to show it.
    set_busy(&ui, cx, false);
    assert_eq!(surfaces(&ui, cx), ["Named by the host"; 3]);
    assert_eq!(
        host.sent("sessions.update"),
        0,
        "a host title is never sent back"
    );
    read(&ui, cx, |shell, _| {
        assert!(shell.error.is_none(), "{:?}", shell.error)
    });
}

#[gpui::test]
fn an_idle_view_still_takes_the_whole_host_summary(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    set_busy(&ui, cx, false);
    host.set("chat", "title", json!("Named by the host"));
    host.set("chat", "updatedAt", json!(9000));
    refresh(&ui, cx);
    assert_eq!(surfaces(&ui, cx), ["Named by the host"; 3]);
    read(&ui, cx, |shell, cx| {
        assert_eq!(shell.sessions[&ui.chat].read(cx).summary().updated_at, 9000);
    });
    assert_eq!(host.sent("sessions.update"), 0);
}

#[gpui::test]
fn a_busy_view_keeps_its_title_when_the_host_has_not_changed_it(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    set_busy(&ui, cx, true);
    refresh(&ui, cx);
    read(&ui, cx, |shell, cx| {
        let view = shell.sessions[&ui.chat].read(cx);
        assert_eq!(view.summary().title, "New chat");
        assert_eq!(view.summary().updated_at, 5555);
    });
    assert_eq!(host.sent("sessions.update"), 0);
}

fn redraws(ui: &Ui, cx: &mut TestAppContext) -> (Arc<AtomicUsize>, gpui::Subscription) {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    let shell = ui.window.root(cx).unwrap();
    let subscription = cx.update(|cx| {
        cx.observe(&shell, move |_, _| {
            counted.fetch_add(1, Ordering::Relaxed);
        })
    });
    (count, subscription)
}

#[gpui::test]
fn a_refresh_that_finds_nothing_new_redraws_nothing(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    refresh(&ui, cx);
    let (shell_draws, _shell) = redraws(&ui, cx);
    let view_draws = Arc::new(AtomicUsize::new(0));
    let counted = view_draws.clone();
    let _view = read(&ui, cx, |shell, cx| {
        cx.observe(&shell.sessions[&ui.chat], move |_, _, _| {
            counted.fetch_add(1, Ordering::Relaxed);
        })
    });
    let asked = host.sent("sessions.list");
    refresh(&ui, cx);
    assert_eq!(host.sent("sessions.list"), asked + 1, "the host was asked");
    assert_eq!(shell_draws.load(Ordering::Relaxed), 0);
    assert_eq!(view_draws.load(Ordering::Relaxed), 0);

    host.set("chat", "title", json!("Named by the host"));
    refresh(&ui, cx);
    assert!(shell_draws.load(Ordering::Relaxed) > 0);
    assert_eq!(surfaces(&ui, cx), ["Named by the host"; 3]);
}

#[gpui::test]
fn a_window_nobody_can_see_is_not_polled(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    let asked = host.sent("sessions.list");
    read(&ui, cx, |shell, cx| shell.remote_poll(false, cx));
    cx.run_until_parked();
    assert_eq!(host.sent("sessions.list"), asked);
    read(&ui, cx, |shell, cx| shell.remote_poll(true, cx));
    wait(cx, |cx| !read(&ui, cx, |shell, _| shell.remote_refreshing));
    assert_eq!(host.sent("sessions.list"), asked + 1);
}

#[gpui::test]
fn a_failed_refresh_blames_only_the_project_it_was_for(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    // A chat of another project is the one on screen when the refresh fails.
    let other = read(&ui, cx, |shell, cx| {
        let other = {
            let store = locked(&shell.store).unwrap();
            let project = store
                .remember_remote_project(
                    &host.environment,
                    &json!({"id":"q","cwd":"/host/else","name":"Else"}),
                )
                .unwrap();
            store.create("codex", &project.key).unwrap()
        };
        let id = other.id;
        shell.add(other, cx);
        shell.workspace.open(id);
        shell.ensure_session(id, cx);
        id
    });
    cx.run_until_parked();
    read(&ui, cx, |shell, cx| {
        shell.sessions[&other].update(cx, |view, _| view.set_status_for_test("Composing".into()));
    });
    host.refuse_lists(true);
    refresh(&ui, cx);
    read(&ui, cx, |shell, cx| {
        assert_eq!(
            shell.sessions[&other].read(cx).status_for_test(),
            "Composing"
        );
    });
}

#[gpui::test]
fn a_window_nobody_can_see_gets_no_display_work_from_the_session_clock(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    let frame = read(&ui, cx, |shell, _| {
        shell.workspace.sidebar_visible = true;
        shell.sidebar_frame.clone()
    });
    let redrawn = Arc::new(AtomicUsize::new(0));
    let counted = redrawn.clone();
    let _frame = cx.update(|cx| {
        cx.observe(&frame, move |_, _| {
            counted.fetch_add(1, Ordering::Relaxed);
        })
    });
    read(&ui, cx, |shell, cx| shell.session_tick(false, cx));
    cx.run_until_parked();
    assert_eq!(redrawn.load(Ordering::Relaxed), 0);
    read(&ui, cx, |shell, cx| shell.session_tick(true, cx));
    cx.run_until_parked();
    assert!(redrawn.load(Ordering::Relaxed) > 0);
}

#[gpui::test]
fn pruning_untabbed_removed_remote_session_forgets_all_registry_state(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![
        host_row("chat", "New chat"),
        host_row("extra", "Removed chat"),
    ]);
    let ui = open(cx, &host);
    refresh(&ui, cx);
    let extra = read(&ui, cx, |shell, _| {
        let extra = shell
            .sessions
            .summaries()
            .find(|(_, s)| s.title == "Removed chat")
            .expect("refresh added second remote session")
            .0;
        assert!(shell.workspace.tab_of(extra).is_none());
        shell.sessions.set_unseen_finished(extra, true);
        shell.sessions.set_worktree(extra, Some("/host/wt".into()));
        shell.sessions.set_details(
            extra,
            monocode_core::store::MobileSessionMetadata {
                model: Some("codex:test".into()),
                ..Default::default()
            },
        );
        extra
    });
    host.state
        .lock()
        .unwrap()
        .rows
        .retain(|row| row["id"] != "extra");
    refresh(&ui, cx);
    read(&ui, cx, |shell, _| {
        assert!(!shell.sessions.contains(extra));
        assert!(shell.sessions.worktree(extra).is_none());
        assert!(shell.sessions.details(extra).is_none());
        assert!(!shell.sessions.is_unseen_finished(extra));
        assert!(!shell.order.contains(&extra));
    });
}

fn pinned(ui: &Ui, cx: &mut TestAppContext) -> bool {
    read(ui, cx, |shell, cx| {
        let shown = shell.session_metadata(ui.chat, cx).unwrap().summary.pinned;
        let row = shell.sessions.summary(ui.chat).unwrap().pinned;
        assert_eq!(shown, row, "the view and the sidebar row agree");
        shown
    })
}

fn pin(ui: &Ui, cx: &mut TestAppContext) {
    ui.window
        .update(cx, |shell, window, cx| {
            shell.run_session_menu(ui.chat, "pin", window, cx)
        })
        .unwrap();
}

#[gpui::test]
fn a_pin_survives_a_listing_read_before_the_host_took_it(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    host.hold_updates();
    pin(&ui, cx);
    assert!(pinned(&ui, cx));
    refresh(&ui, cx);
    assert_eq!(host.sent("sessions.update"), 1);
    assert!(pinned(&ui, cx), "a stale listing must not unpin it");
    host.release_updates();
    refresh(&ui, cx);
    assert!(pinned(&ui, cx));
    // The host has it now, so its listings are believed again.
    host.set("chat", "pinned", json!(false));
    refresh(&ui, cx);
    assert!(!pinned(&ui, cx), "another desktop's unpin shows");
    read(&ui, cx, |shell, _| assert!(shell.error.is_none()));
}

#[gpui::test]
fn a_rename_survives_a_listing_read_before_the_host_took_it(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    host.hold_updates();
    read(&ui, cx, |shell, cx| {
        shell.remote_edit(
            "rename the session",
            &[ui.chat],
            super::RemoteEdit::Title("Mine".into()),
            cx,
        )
    });
    refresh(&ui, cx);
    assert_eq!(surfaces(&ui, cx), ["Mine"; 3]);
    host.release_updates();
    refresh(&ui, cx);
    host.set("chat", "title", json!("Named elsewhere"));
    refresh(&ui, cx);
    assert_eq!(surfaces(&ui, cx), ["Named elsewhere"; 3]);
}

#[gpui::test]
fn a_pin_the_host_refuses_comes_back_off_with_the_error(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "New chat")]);
    let ui = open(cx, &host);
    host.refuse_updates();
    pin(&ui, cx);
    cx.run_until_parked();
    assert!(!pinned(&ui, cx));
    read(&ui, cx, |shell, _| {
        let error = shell.error.clone().unwrap_or_default();
        assert!(error.starts_with("Could not pin the session"), "{error}");
    });
    refresh(&ui, cx);
    assert!(!pinned(&ui, cx));
}

#[test]
fn a_failed_edit_after_an_accepted_one_puts_back_what_the_host_took() {
    use super::{RemoteEdit, UnechoedEdits};
    let mut edits = UnechoedEdits::default();
    let pin = edits.record(
        &RemoteEdit::Pinned(true),
        vec![(1, RemoteEdit::Pinned(false))],
    );
    edits.accepted(pin);
    let unpin = edits.record(
        &RemoteEdit::Pinned(false),
        vec![(1, RemoteEdit::Pinned(true))],
    );
    assert_eq!(edits.failed(unpin), [(1, RemoteEdit::Pinned(true))]);
}

#[gpui::test]
fn remote_poll_idles_when_local_and_wakes_for_remote_project_or_chat(cx: &mut TestAppContext) {
    let host = FakeHost::new(vec![host_row("chat", "Existing remote")]);
    let store = Store::open(std::path::Path::new(":memory:")).unwrap();
    let project = store
        .remember_remote_project(
            &host.environment,
            &json!({"id":"p","cwd":"/host/ws","name":"WS"}),
        )
        .unwrap();
    let values = host.state.lock().unwrap().rows.clone();
    let remote_chat = store
        .register_remote_summary(&project, &values[0])
        .unwrap()
        .id;
    let local_chat = store.create("codex", "/work/local").unwrap().id;
    let summaries = store.sessions().unwrap();
    let mut state = Workspace::default();
    state.add_project("/work/local");
    state.add_project(&project.key);
    state.open(local_chat);
    // Keep the remote project focused on Notes so select_project exercises the
    // shell's remote poller against `host` without opening an active remote
    // chat against process-wide default connections.
    let remote_scope = format!(
        "{}\0{}",
        monocode_core::util::paths::path_key(&project.key),
        monocode_core::util::paths::path_key(&project.key),
    );
    state.remember_title_tab(
        remote_scope,
        crate::workspace::TitleTab::App(crate::workspace::AppView::Notes),
    );
    let saved = serde_json::to_string(&state).unwrap();
    let store = Database::new(store);
    let client = host.client.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| {
                let mut shell = Shell::new(
                    store,
                    summaries,
                    "/work/local".into(),
                    Some(saved),
                    window,
                    cx,
                );
                shell.remote = client;
                shell
            })
        })
        .unwrap()
    });
    cx.run_until_parked();

    // First 3 s beat sees a local workspace with no live remote views and goes idle.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let after_first = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    assert_eq!(after_first, 1);

    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(
        window
            .read_with(cx, |shell, _| shell.remote_poll_ticks)
            .unwrap(),
        after_first,
        "local project with no live remote chats must not keep waking every 3 s"
    );
    assert_eq!(host.sent("sessions.list"), 0);

    // Switching to a remote project wakes the poller and resumes its 3 s cadence.
    window
        .update(cx, |shell, window, cx| {
            shell.select_project(project.key.clone(), window, cx);
        })
        .unwrap();
    cx.run_until_parked();
    let after_switch = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    assert!(
        after_switch > after_first,
        "switching to a remote project wakes remote_poll"
    );
    assert!(host.sent("sessions.list") >= 1);

    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let after_remote_tick = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    assert!(
        after_remote_tick > after_switch,
        "remote project keeps polling every 3 s"
    );

    // Returning to a local project lets the poller go idle again.
    window
        .update(cx, |shell, window, cx| {
            shell.select_project("/work/local".into(), window, cx);
        })
        .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let after_back_local = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(
        window
            .read_with(cx, |shell, _| shell.remote_poll_ticks)
            .unwrap(),
        after_back_local,
        "returning to a local project with no live remote chats idles again"
    );

    // Materializing a remote chat while on a local project wakes the poller again.
    window
        .update(cx, |shell, _, cx| {
            assert!(shell.ensure_session(remote_chat, cx).is_some());
        })
        .unwrap();
    cx.run_until_parked();
    let after_remote_chat = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    assert!(
        after_remote_chat > after_back_local,
        "opening or restoring a remote chat wakes remote_poll"
    );

    // Evicting the last live remote view lets the poller idle again.
    window
        .update(cx, |shell, _, cx| {
            assert!(shell.sessions.evict_view(remote_chat, cx));
        })
        .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let after_evict = window
        .read_with(cx, |shell, _| shell.remote_poll_ticks)
        .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(
        window
            .read_with(cx, |shell, _| shell.remote_poll_ticks)
            .unwrap(),
        after_evict,
        "evicting the last live remote view idles remote_poll again"
    );
}
