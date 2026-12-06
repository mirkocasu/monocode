use super::*;
use crate::{agent::Settings, store::Store};

#[test]
fn account_metadata_selection_and_removal_round_trip_without_credentials() {
    let mut book = Book::default();
    let account = book.add(Kind::Codex, "  Work   account  ").unwrap();
    assert_eq!(account.label, "Work account");
    let second = book.add(Kind::Codex, "Second").unwrap();
    book.rename(Kind::Codex, &account.id, "Work account")
        .unwrap();
    assert_eq!(
        book.list(Kind::Codex)
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        vec![DEFAULT, account.id.as_str(), second.id.as_str()]
    );
    book.select(Kind::Codex, "/work/project/", &account.id)
        .unwrap();
    assert_eq!(book.selected(Kind::Codex, "/work/project"), account.id);
    assert_eq!(book.selected(Kind::Claude, "/work/project"), DEFAULT);
    assert_eq!(book.selected(Kind::Codex, "/other"), DEFAULT);
    book.rename(Kind::Codex, DEFAULT, "Personal").unwrap();
    assert_eq!(book.list(Kind::Codex)[0].label, "Personal");
    assert!(book.remove(Kind::Codex, DEFAULT).is_err());
    assert!(book.add(Kind::Devin, "Second").is_err());
    assert!(book.add(Kind::OpenCode, "Second").is_err());
    let store = Store::open(Path::new(":memory:")).unwrap();
    store.save_provider_accounts(&book).unwrap();
    let mut saved = store.provider_accounts().unwrap();
    assert_eq!(saved.selected(Kind::Codex, "/work/project"), account.id);
    saved.remove(Kind::Codex, &account.id).unwrap();
    assert_eq!(saved.selected(Kind::Codex, "/work/project"), DEFAULT);
    assert!(!saved.exists(Kind::Codex, &account.id));
}

#[test]
fn isolated_profiles_override_environment_and_cannot_escape_their_root() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new("work-1", root.path());
    for kind in [Kind::Codex, Kind::Claude] {
        let mut command = Command::new("provider");
        command
            .env("OPENAI_API_KEY", "fixture")
            .env("ANTHROPIC_API_KEY", "fixture");
        profile.apply(kind, &mut command).unwrap();
        let env: HashMap<_, _> = command.get_envs().collect();
        let (home, secret) = if kind == Kind::Codex {
            ("CODEX_HOME", "OPENAI_API_KEY")
        } else {
            ("CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY")
        };
        assert_eq!(
            env[std::ffi::OsStr::new(home)],
            profile
                .directory(kind)
                .unwrap()
                .as_deref()
                .map(Path::as_os_str)
        );
        assert_eq!(env[std::ffi::OsStr::new(secret)], None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(profile.home(kind).unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }
    for id in ["../outside", "a/b", "", "hello world"] {
        assert!(Profile::new(id, root.path())
            .directory(Kind::Codex)
            .is_err());
    }
    assert!(profile.directory(Kind::Devin).is_err());
    assert_eq!(Profile::new(DEFAULT, root.path()), Profile::default());
    assert!(Profile::default().remove_credentials(Kind::Codex).is_err());
    let serialized = serde_json::to_string(&Settings {
        account: profile,
        ..Default::default()
    })
    .unwrap();
    assert!(!serialized.contains(root.path().to_str().unwrap()));
    let saved: Settings = serde_json::from_str(&serialized).unwrap();
    assert_eq!(saved.account.id, "work-1");
    assert!(saved.account.root.is_none());
}

#[test]
fn removing_a_private_codex_profile_preserves_other_accounts() {
    let root = tempfile::tempdir().unwrap();
    let first = Profile::new("first", root.path());
    let second = Profile::new("second", root.path());
    for profile in [&first, &second] {
        profile
            .apply(Kind::Codex, &mut Command::new("fixture"))
            .unwrap();
        std::fs::write(
            profile.home(Kind::Codex).unwrap().join("auth.json"),
            "fixture",
        )
        .unwrap();
    }
    first.remove_credentials(Kind::Codex).unwrap();
    assert!(!first.home(Kind::Codex).unwrap().exists());
    assert!(second.home(Kind::Codex).unwrap().join("auth.json").exists());
}

#[cfg(unix)]
mod codex_cli {
    use super::*;
    use crate::{
        catalog,
        provider::{self, Request},
        usage,
    };
    use std::{
        os::unix::fs::PermissionsExt,
        sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard},
    };

    const PROVIDER: &str = r#"#!/usr/bin/env python3
import base64, json, os, pathlib, sys, uuid
home = pathlib.Path(os.environ['CODEX_HOME'])
assert 'OPENAI_API_KEY' not in os.environ
home.mkdir(parents=True, exist_ok=True)
label = home.name
if sys.argv[1:] == ['login']:
    payload = base64.urlsafe_b64encode(json.dumps({'email': label+'@fixture.test'}).encode()).decode().rstrip('=')
    (home/'auth.json').write_text(json.dumps({'tokens':{'id_token':'fixture.'+payload+'.fixture'}}))
    sys.exit(0)
if sys.argv[1:] == ['logout']:
    (home/'auth.json').unlink(missing_ok=True)
    sys.exit(0)
for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    params = request.get('params', {})
    with (home/'trace.jsonl').open('a') as f: f.write(json.dumps(request)+'\n')
    if method == 'initialized': continue
    result = {}
    if method == 'model/list':
        if params.get('cursor') == 'next': result = {'data':[{'model':label+'-page2','displayName':'ZZZ second page'}]}
        else: result = {'data':[{'model': label+'-'+(home/'model').read_text(), 'displayName':label}], 'nextCursor':'next'}
    elif method == 'account/rateLimits/read': result = {'rateLimits':{'primary':{'usedPercent':11 if label=='one' else 88,'windowDurationMins':300}}}
    elif method == 'account/rateLimitResetCredit/consume':
        assert params['creditId'] == 'fixture-credit' and uuid.UUID(params['idempotencyKey']).version == 4
        result = {'outcome':'reset'}
    elif method in ['thread/start','thread/resume']: result = {'thread':{'id':'fixture-thread'}}
    print(json.dumps({'id':request.get('id'), 'result':result}), flush=True)
    if method == 'turn/start':
        print(json.dumps({'method':'item/agentMessage/delta','params':{'itemId':'answer','delta':label}}), flush=True)
        print(json.dumps({'method':'turn/completed','params':{'turn':{'status':'completed'}}}), flush=True)
"#;

    /// `provider::resolve` reads the binary from the process environment, so
    /// the tests that point it at a fixture take turns.
    static ENVIRONMENT: Mutex<()> = Mutex::new(());
    const KEY: &str = "MONOCODE_CODEX_BINARY";

    struct Fixture {
        dir: tempfile::TempDir,
        binary: PathBuf,
        previous: Option<std::ffi::OsString>,
        _turn: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            let turn = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let binary = dir.path().join("provider");
            std::fs::write(&binary, PROVIDER).unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            let previous = std::env::var_os(KEY);
            unsafe {
                std::env::set_var(KEY, &binary);
            }
            Self {
                dir,
                binary,
                previous,
                _turn: turn,
            }
        }

        fn profile(&self, name: &str) -> Profile {
            Profile::new(name, self.dir.path())
        }

        fn sign_in(&self, name: &str) -> Profile {
            let profile = self.profile(name);
            authenticate(
                Kind::Codex,
                &profile,
                AuthAction::SignIn,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
            profile
        }

        fn set_model(&self, profile: &Profile, model: &str) {
            std::fs::write(profile.home(Kind::Codex).unwrap().join("model"), model).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(KEY, value),
                    None => std::env::remove_var(KEY),
                }
            }
        }
    }

    fn model_ids(profile: &Profile) -> Vec<String> {
        catalog::models_for_blocking(Kind::Codex, profile)
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect()
    }

    #[test]
    fn signing_in_and_out_touches_only_that_profile() {
        let f = Fixture::new();
        let one = f.sign_in("one");
        let two = f.sign_in("two");
        assert_eq!(
            one.identity(Kind::Codex).unwrap().email.unwrap(),
            "one@fixture.test"
        );
        assert_eq!(
            two.identity(Kind::Codex).unwrap().email.unwrap(),
            "two@fixture.test"
        );
        authenticate(
            Kind::Codex,
            &one,
            AuthAction::SignOut,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert!(one.identity(Kind::Codex).is_none());
        assert!(two.identity(Kind::Codex).is_some());
    }

    #[test]
    fn model_lists_follow_every_page_and_are_cached_until_invalidated() {
        let f = Fixture::new();
        let one = f.sign_in("one");
        let two = f.sign_in("two");
        f.set_model(&one, "first");
        f.set_model(&two, "first");
        let ids = model_ids(&one);
        assert_eq!(ids, ["one-first", "one-page2"]);
        assert_eq!(model_ids(&two), ["two-first", "two-page2"]);

        f.set_model(&one, "second");
        assert_eq!(model_ids(&one), ids, "the cached list is served");
        catalog::invalidate(Kind::Codex, &one);
        assert_eq!(model_ids(&one)[0], "one-second");
        assert_eq!(
            model_ids(&two)[0],
            "two-first",
            "other profiles keep theirs"
        );
    }

    #[test]
    fn usage_and_rate_limit_resets_use_the_profile_they_were_asked_for() {
        let f = Fixture::new();
        for (name, used) in [("one", 11.), ("two", 88.)] {
            let profile = f.sign_in(name);
            assert_eq!(
                usage::fetch_for(Kind::Codex, &profile, None)
                    .unwrap()
                    .windows[0]
                    .used_percent,
                used
            );
            assert_eq!(
                usage::consume_reset(&profile, Some("fixture-credit")).unwrap(),
                usage::ResetOutcome::Reset
            );
        }
    }

    #[test]
    fn text_jobs_run_in_the_private_home_of_their_profile() {
        let f = Fixture::new();
        for name in ["one", "two"] {
            let profile = f.sign_in(name);
            let request = Request {
                owner: None,
                kind: Kind::Codex,
                binary: f.binary.clone(),
                cwd: f.dir.path().into(),
                prompt: "Title".into(),
                provider_id: None,
                model: None,
                settings: Settings {
                    account: profile,
                    ..Default::default()
                },
                turn: Default::default(),
            };
            assert_eq!(
                provider::run_text(request, Arc::new(AtomicBool::new(false))).unwrap(),
                name
            );
        }
    }
}

#[test]
fn claude_entrypoint_label_is_opt_in_and_nested_markers_are_scrubbed() {
    let root = tempfile::tempdir().unwrap();
    let check = |on: bool, profile: &Profile| {
        let mut command = Command::new("provider");
        command
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_SSE_PORT", "12345")
            .env("CLAUDE_CODE_ENTRYPOINT", "cli");
        profile
            .apply_labelled(Kind::Claude, &mut command, on, None)
            .unwrap();
        let env: HashMap<_, _> = command.get_envs().collect();
        assert_eq!(env[std::ffi::OsStr::new("CLAUDECODE")], None);
        assert_eq!(env[std::ffi::OsStr::new("CLAUDE_CODE_SSE_PORT")], None);
        env[std::ffi::OsStr::new("CLAUDE_CODE_ENTRYPOINT")].map(|v| v.to_owned())
    };
    for profile in [Profile::default(), Profile::new("work-1", root.path())] {
        assert_eq!(check(true, &profile), Some("monocode".into()));
        assert_eq!(check(false, &profile), None);
    }
}

#[test]
fn profile_layout_isolates_default_claude_honours_codex_home_and_attaches_root_only_for_profiles() {
    let root = Path::new("/data");
    let home = Path::new("/home/user");
    let default = Profile::default();

    assert_eq!(
        default.claude_json_with(|| Some(home.into())).unwrap(),
        home.join(".claude.json")
    );
    assert_eq!(
        default
            .home_with(
                Kind::Claude,
                |k| (k == "CLAUDE_CONFIG_DIR").then(|| "/custom/claude".into()),
                || Some(home.into()),
            )
            .unwrap(),
        home.join(".claude")
    );
    assert_eq!(
        default
            .home_with(Kind::Codex, |_| Some("".into()), || Some(home.into()))
            .unwrap(),
        home.join(".codex")
    );
    assert_eq!(
        default
            .home_with(
                Kind::Codex,
                |k| (k == "CODEX_HOME").then(|| "/custom/codex".into()),
                || Some(home.into()),
            )
            .unwrap(),
        PathBuf::from("/custom/codex")
    );

    let profile = Profile::new("work", root);
    assert_eq!(
        profile.claude_json_with(|| Some(home.into())).unwrap(),
        root.join("provider-accounts/claude/work/.claude.json")
    );

    let mut default_with_root = Profile {
        id: DEFAULT.into(),
        root: Some(root.into()),
    };
    default_with_root.attach_root(Some(root));
    assert!(default_with_root.root.is_none());

    let mut pending = Profile {
        id: "work".into(),
        root: None,
    };
    pending.attach_root(Some(root));
    assert_eq!(pending.root.as_deref(), Some(root));
}

#[test]
fn default_claude_account_launches_with_default_credential_store_and_clears_inherited_config_dir() {
    let mut command = Command::new("claude");
    command
        .env("CLAUDE_CONFIG_DIR", "/tmp/inherited")
        .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/tmp/inherited");
    Profile::default()
        .apply_with_resume(Kind::Claude, &mut command, None)
        .unwrap();
    let envs: HashMap<_, _> = command.get_envs().collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new("CLAUDE_SECURESTORAGE_CONFIG_DIR")),
        Some(&Some(claude_credential_selector(None)))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")),
        Some(&None)
    );
}

#[test]
fn resume_keeps_inherited_claude_config_dir_only_for_legacy_transcripts() {
    let root = tempfile::tempdir().unwrap();
    let default = root.path().join("default");
    let inherited = root.path().join("inherited");
    let transcript = |dir: &Path, id: &str| {
        let project = dir.join("projects").join("-repo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{id}.jsonl")), "").unwrap();
    };
    transcript(&inherited, "old");
    transcript(&inherited, "both");
    transcript(&default, "both");
    transcript(&default, "new");

    assert_eq!(
        legacy_transcript_dir("old", &default, inherited.clone()),
        Some(inherited.clone())
    );
    assert_eq!(
        legacy_transcript_dir("both", &default, inherited.clone()),
        None
    );
    assert_eq!(
        legacy_transcript_dir("new", &default, inherited.clone()),
        None
    );
    assert_eq!(
        legacy_transcript_dir("missing", &default, inherited.clone()),
        None
    );
    assert_eq!(legacy_transcript_dir("../old", &default, inherited), None);
}

#[test]
fn book_exists_and_label_match_list_without_allocating_for_other_entries() {
    let mut book = Book::default();
    let added = book.add(Kind::Codex, "  Work   ").unwrap();
    assert!(book.exists(Kind::Codex, DEFAULT));
    assert!(book.exists(Kind::Codex, &added.id));
    assert!(!book.exists(Kind::Codex, "missing"));
    assert!(!book.exists(Kind::Devin, &added.id));
    assert!(book.exists(Kind::Devin, DEFAULT));
    assert!(!book.exists(Kind::Cursor, DEFAULT));
    assert_eq!(
        book.account_label(Kind::Codex, DEFAULT).as_deref(),
        Some("Default account")
    );
    assert_eq!(
        book.account_label(Kind::Codex, &added.id).as_deref(),
        Some("Work")
    );
    assert_eq!(book.account_label(Kind::Codex, "missing"), None);
}
