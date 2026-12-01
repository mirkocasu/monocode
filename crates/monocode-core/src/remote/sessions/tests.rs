use super::*;
use crate::remote::test_host::{gated_host, host_fixture};
use crate::store::HOST_OWNED;
use std::path::Path;
use std::time::Duration;

struct Fixture {
    store: Arc<Mutex<Store>>,
    client: Arc<Connections>,
    id: i64,
    _dir: tempfile::TempDir,
}

/// A store holding one conversation bound to host session `host-session`, and
/// connections that know `url` as machine `env`.
fn fixture(url: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("remote-machines.json"),
        serde_json::to_string(&json!([{
            "id":"machine","name":"Host","endpoint":url,"environmentId":"env","token":"t".repeat(43)
        }]))
        .unwrap(),
    )
    .unwrap();
    let store = Store::open(Path::new(":memory:")).unwrap();
    let project = store
        .remember_remote_project("env", &json!({"id":"project","cwd":"/host/repo"}))
        .unwrap();
    let id = store.create("codex", &project.key).unwrap().id;
    let mut binding = store.remote_session(id).unwrap().unwrap();
    binding.session_id = Some("host-session".into());
    store.save_remote_session(&binding).unwrap();
    Fixture {
        store: Arc::new(Mutex::new(store)),
        client: Arc::new(Connections::new(dir.path())),
        id,
        _dir: dir,
    }
}

impl Fixture {
    fn sessions(&self) -> RemoteSessions {
        RemoteSessions::with_connections(self.store.clone(), self.client.clone())
    }
    fn summary(&self) -> crate::store::Session {
        self.store
            .lock()
            .unwrap()
            .remote_session(self.id)
            .unwrap()
            .unwrap()
            .summary
    }
}

#[test]
fn the_store_is_free_while_the_host_answers() {
    let (url, requests, release, server) = gated_host(json!({"result":{}}));
    let fixture = fixture(&url);
    let sessions = fixture.sessions();
    let id = fixture.id;
    let call = std::thread::spawn(move || sessions.set_title(id, "Renamed"));
    let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.payload["method"], "sessions.update");
    assert!(
        fixture.store.try_lock().is_ok(),
        "no round trip holds the store"
    );
    assert_eq!(fixture.summary().title, "New Codex session");
    release.send(()).unwrap();
    call.join().unwrap().unwrap();
    server.join().unwrap();
    assert_eq!(request.payload["params"]["title"], "Renamed");
    assert_eq!(request.payload["params"]["sessionId"], "host-session");
    assert_eq!(request.payload["params"]["projectId"], "project");
    assert_eq!(fixture.summary().title, "Renamed");
}

#[test]
fn a_host_that_refuses_leaves_the_store_as_it_was() {
    let (url, _requests, server) = {
        let (url, requests, server) = host_fixture(vec![json!({"error":"no such session"})]);
        (url, requests, server)
    };
    let fixture = fixture(&url);
    let error = fixture
        .sessions()
        .set_archived(fixture.id, true)
        .unwrap_err();
    server.join().unwrap();
    assert!(error.contains("no such session"), "{error}");
    assert!(!fixture.summary().archived);
}

#[test]
fn the_store_alone_will_not_change_what_the_host_owns() {
    let fixture = fixture("http://127.0.0.1:9");
    let store = fixture.store.lock().unwrap();
    for result in [
        store.title(fixture.id, "x"),
        store.set_archived(fixture.id, true),
        store.set_pinned(&[fixture.id], true),
        store.set_work_item(fixture.id, None),
        store.load(fixture.id).map(|_| ()),
        store.delete(fixture.id).map(|_| ()),
        store
            .replace_title(fixture.id, "New Codex session", "x")
            .map(|_| ()),
    ] {
        assert_eq!(result.unwrap_err(), HOST_OWNED);
    }
    assert_eq!(
        store
            .remote_session(fixture.id)
            .unwrap()
            .unwrap()
            .summary
            .title,
        "New Codex session"
    );
}

#[test]
fn a_remote_draft_the_host_has_not_seen_is_the_stores_to_change() {
    let fixture = fixture("http://127.0.0.1:9");
    let draft = {
        let store = fixture.store.lock().unwrap();
        let key = store.remote_projects().unwrap().into_keys().next().unwrap();
        store.create("codex", &key).unwrap().id
    };
    let sessions = fixture.sessions();
    sessions.set_title(draft, "Draft name").unwrap();
    sessions.set_pinned(&[draft], true).unwrap();
    let store = fixture.store.lock().unwrap();
    let summary = store.remote_session(draft).unwrap().unwrap().summary;
    assert_eq!(summary.title, "Draft name");
    assert!(summary.pinned);
}

#[test]
fn deleting_asks_the_host_before_the_store_forgets_the_conversation() {
    let (url, requests, server) = host_fixture(vec![json!({"result":{}})]);
    let fixture = fixture(&url);
    fixture.sessions().delete(fixture.id).unwrap().forget();
    server.join().unwrap();
    let request = requests.recv().unwrap();
    assert_eq!(request.payload["method"], "sessions.delete");
    assert_eq!(request.payload["params"]["sessionId"], "host-session");
    assert!(fixture
        .store
        .lock()
        .unwrap()
        .remote_session(fixture.id)
        .unwrap()
        .is_none());
}

#[test]
fn pinning_mixes_local_and_hosted_conversations() {
    let (url, requests, server) = host_fixture(vec![json!({"result":{}})]);
    let fixture = fixture(&url);
    let local = fixture
        .store
        .lock()
        .unwrap()
        .create("codex", "/work/local")
        .unwrap()
        .id;
    fixture
        .sessions()
        .set_pinned(&[local, fixture.id], true)
        .unwrap();
    server.join().unwrap();
    assert_eq!(requests.recv().unwrap().payload["params"]["pinned"], true);
    assert!(fixture.summary().pinned);
    let store = fixture.store.lock().unwrap();
    assert!(store
        .sessions()
        .unwrap()
        .iter()
        .any(|session| session.id == local && session.pinned));
}

#[test]
fn a_hosted_transcript_comes_from_the_host() {
    let snapshot = json!({"result":{"kind":"snapshot","value":{
        "revision":3,"status":"idle","session":{"id":"host-session","blocks":[
            {"id":"u","role":"user","text":"hello from the host"}]}}}});
    let (url, _requests, server) = host_fixture(vec![snapshot]);
    let fixture = fixture(&url);
    let transcript = fixture.sessions().load(fixture.id).unwrap();
    server.join().unwrap();
    assert_eq!(transcript.rows[0].text, "hello from the host");
}

#[test]
fn a_host_title_is_only_replaced_when_it_is_the_expected_one() {
    let (url, requests, server) = host_fixture(vec![json!({"result":{}})]);
    let fixture = fixture(&url);
    let sessions = fixture.sessions();
    assert!(!sessions
        .replace_title(fixture.id, "Not this one", "Named")
        .unwrap());
    assert!(sessions
        .replace_title(fixture.id, "New Codex session", "Named")
        .unwrap());
    server.join().unwrap();
    assert_eq!(requests.iter().count(), 1);
    assert_eq!(fixture.summary().title, "Named");
}
