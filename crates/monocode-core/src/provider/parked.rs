//! Bounded, expiring provider processes. Each warm process belongs to one
//! conversation, account, directory and launch configuration.
use super::*;
use std::sync::{atomic::AtomicUsize, Condvar, OnceLock};
type WriteRequest = (Vec<u8>, mpsc::Sender<std::io::Result<()>>);
pub(super) struct Input {
    sender: Option<mpsc::Sender<WriteRequest>>,
}
impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let (reply, result) = mpsc::channel();
        self.sender
            .as_ref()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Provider input closed")
            })?
            .send((bytes.to_vec(), reply))
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Provider input closed")
            })?;
        result
            .recv_timeout(Duration::from_secs(15))
            .map_err(|error| {
                std::io::Error::new(
                    if error == mpsc::RecvTimeoutError::Timeout {
                        std::io::ErrorKind::TimedOut
                    } else {
                        std::io::ErrorKind::BrokenPipe
                    },
                    "Provider stdin write failed or timed out",
                )
            })??;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub(super) struct Wire {
    pub child: std::process::Child,
    pub stdin: Input,
    pub rx: mpsc::Receiver<Result<Vec<u8>, String>>,
    pub tail: Arc<Mutex<Vec<u8>>>,
    /// Closes as soon as `stderr_reader` reaches EOF, bounding exit waits.
    pub stderr_done: mpsc::Receiver<()>,
    reader: Option<thread::JoinHandle<()>>,
    stderr_reader: Option<thread::JoinHandle<()>>,
    writer: Option<thread::JoinHandle<()>>,
    // Held until the child is gone, which may be after `Wire` is dropped.
    _registration: Option<process::Registration>,
    _account: Option<crate::accounts::Tracked>,
}
impl Wire {
    pub fn spawn(command: &mut Command, request: &Request) -> Result<Self, String> {
        let launch::Spawned {
            mut child,
            registration,
            account,
        } = launch::spawn(command, request)?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // A 15s write deadline: a wedged child must not leave a worker stuck
        // forever in a full stdin pipe.
        let (writes, requests) = mpsc::channel::<WriteRequest>();
        let writer = thread::spawn(move || {
            while let Ok((bytes, reply)) = requests.recv() {
                let result = stdin.write_all(&bytes).and_then(|_| stdin.flush());
                let failed = result.is_err();
                let _ = reply.send(result);
                if failed {
                    break;
                }
            }
        });
        let (tx, rx) = mpsc::sync_channel(16);
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut bytes = Vec::new();
                // History and tool snapshots can be large, so read each complete
                // JSON line without a size cap.
                match reader.read_until(b'\n', &mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(bytes)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });
        let tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_tail = tail.clone();
        let (stderr_drained, stderr_done) = mpsc::channel::<()>();
        let stderr_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut tail = stderr_tail.lock().unwrap();
                tail.extend_from_slice(&chunk[..n]);
                let excess = tail.len().saturating_sub(8192);
                tail.drain(..excess);
            }
            drop(stderr_drained);
        });
        Ok(Self {
            child,
            stdin: Input {
                sender: Some(writes),
            },
            rx,
            tail,
            stderr_done,
            reader: Some(reader),
            stderr_reader: Some(stderr_reader),
            writer: Some(writer),
            _registration: Some(registration),
            _account: Some(account),
        })
    }
}

/// Wait up to `timeout` for `stderr_reader` to reach EOF, then return the
/// captured stderr tail. Returns immediately once the child closes stderr.
pub(super) fn drain_stderr(
    done: &mpsc::Receiver<()>,
    tail: &Arc<Mutex<Vec<u8>>>,
    timeout: Duration,
) -> String {
    let _ = done.recv_timeout(timeout);
    String::from_utf8_lossy(&tail.lock().unwrap()).into_owned()
}
impl Drop for Wire {
    /// Close stdin and let the provider exit on its own before any signal, on
    /// a background thread: `process::retire_pid` explains why a hard kill can
    /// sign Claude out. Pool locks and turn completion never wait on this.
    #[cfg(unix)]
    fn drop(&mut self) {
        self.stdin.sender.take();
        // Disconnect before joining so a bounded stdout sender cannot deadlock.
        let (_, empty) = mpsc::channel();
        drop(std::mem::replace(&mut self.rx, empty));
        let pid = self.child.id();
        let threads = [
            self.writer.take(),
            self.reader.take(),
            self.stderr_reader.take(),
        ];
        let held = (self._registration.take(), self._account.take());
        thread::spawn(move || {
            process::retire_pid(pid, || {
                for t in threads.into_iter().flatten() {
                    let _ = t.join();
                }
            });
            drop(held);
        });
    }
    #[cfg(not(unix))]
    fn drop(&mut self) {
        process::terminate(&mut self.child);
        self.stdin.sender.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        // Disconnect before joining so a bounded stdout sender cannot deadlock.
        let (_, empty) = mpsc::channel();
        drop(std::mem::replace(&mut self.rx, empty));
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
        if let Some(t) = self.stderr_reader.take() {
            let _ = t.join();
        }
    }
}
/// Everything that decides how a provider process is launched. Both structs
/// are taken apart without `..`, so a field added to either has to be placed
/// here, or marked as not affecting the launch, before this compiles.
pub(super) fn key(request: &Request) -> String {
    let Settings {
        account,
        usage_limit: _,
        revision: _,
        model: _,
        effort,
        access,
        fast,
        service_tier,
        thinking,
        model_settings,
        plan,
        operator,
        operator_enabled,
        orchestrator,
        orchestration_worker: _,
        new_worktree: _,
        worktree_base: _,
        worktree_cwd: _,
        worktree_removed: _,
        handoff: _,
        pending_provider_switch: _,
    } = &request.settings;
    let TurnRequest {
        remote_action: _,
        text_only,
        text_deadline: _,
        prepared_prompt: _,
        turn_model: _,
        disable_claude_hooks,
        disabled_skill_paths: _,
        environment,
        mono,
        mono_message_id: _,
        mono_sent_at: _,
        internal_message: _,
        action: _,
        attachments: _,
        resume_after_restart: _,
        restart_continuation: _,
    } = &request.turn;
    // Claude takes the Mono's instructions as a launch argument, so a warm
    // process keeps the old ones after the Mono is edited.
    let instructions = mono
        .as_ref()
        .filter(|_| request.kind == Kind::Claude)
        .map(|mono| {
            crate::util::ids::content_hash(&crate::mono::instructions(&mono.mono, &mono.executable))
        });
    json!([
        request.owner,
        request.kind.id(),
        request.binary,
        request.cwd,
        request.provider_id,
        request.model,
        [
            account,
            effort,
            access,
            fast,
            service_tier,
            thinking,
            model_settings,
            plan,
            operator,
            operator_enabled,
            orchestrator
        ],
        environment,
        mono.as_ref().map(|mono| (&mono.root, &mono.mono.id)),
        instructions,
        text_only,
        disable_claude_hooks,
        crate::accounts::claude_entrypoint()
    ])
    .to_string()
}
/// How long an idle provider process stays warm, and how long a stopped one
/// may take to settle before it is retired.
pub(super) const IDLE_EXPIRY: Duration = Duration::from_secs(180);
/// Hard ceiling for keeping a Pi/omp process alive solely for background
/// subagent runs, so a stuck runner cannot pin a process indefinitely.
const BACKGROUND_CEILING: Duration = Duration::from_secs(30 * 60);
/// Brief grace window after the last `subagent-notify` clears `background_runs`
/// so a notification-triggered `agent_start` is observed before idling.
const BACKGROUND_SETTLE_GRACE: Duration = Duration::from_millis(250);
static LIMIT: AtomicUsize = AtomicUsize::new(0);

/// A warm process: a stdio provider with its protocol state, or an OpenCode
/// v1 server.
pub(super) enum Warm {
    Stdio(Wire, Box<Protocol>),
    OpenCode(super::opencode::Server),
}
impl Warm {
    fn child(&mut self) -> &mut std::process::Child {
        match self {
            Self::Stdio(wire, _) => &mut wire.child,
            Self::OpenCode(server) => &mut server.child,
        }
    }
}
struct Entry {
    warm: Warm,
    key: String,
    binding: Binding,
    at: Instant,
    owner: Option<i64>,
}
impl Entry {
    fn retired(&mut self) -> bool {
        self.at.elapsed() >= IDLE_EXPIRY || !matches!(self.warm.child().try_wait(), Ok(None))
    }
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Binding {
    kind: Kind,
    session: Option<String>,
    account: String,
    cwd: PathBuf,
}
impl Binding {
    pub(super) fn request(request: &Request) -> Self {
        Self {
            kind: request.kind,
            session: request.provider_id.clone(),
            account: request.settings.account.id.clone(),
            cwd: request.cwd.clone(),
        }
    }
    pub(super) fn session(kind: Kind, session: &str, account: &str, cwd: &Path) -> Self {
        Self {
            kind,
            session: Some(session.into()),
            account: account.into(),
            cwd: cwd.into(),
        }
    }
}

struct BackgroundWatch {
    key: String,
    binding: Binding,
    token: u64,
    reclaim: mpsc::Sender<mpsc::Sender<Warm>>,
}

/// One idle policy for every warm process: one budget, one expiry and one
/// timer thread, which sleeps until the next expiry and exits when the pool
/// is empty.
#[derive(Default)]
struct Pool {
    entries: Vec<Entry>,
    /// The conversations currently shown, which the budget evicts last.
    selected: std::collections::HashSet<i64>,
    /// Stopped processes still draining their cancelled turn. Forgetting a
    /// binding removes its registration, so the drain never parks it.
    settling: Vec<(Binding, u64)>,
    /// Pi/omp processes kept alive while background subagents are still
    /// running so `wire.rx` stays drained and child runners survive idle expiry.
    background: Vec<BackgroundWatch>,
    settle_sequence: u64,
    timer: bool,
    dirty: bool,
}
impl Pool {
    fn evict(&mut self) -> Vec<Entry> {
        let limit = LIMIT.load(Ordering::Relaxed);
        let mut retired = Vec::new();
        let mut index = 0;
        while index < self.entries.len() {
            if limit == 0 || self.entries[index].retired() {
                retired.push(self.entries.remove(index));
            } else {
                index += 1;
            }
        }
        // Entries are kept in parking order, so the oldest come first.
        let mut excess = self.entries.len().saturating_sub(limit);
        let mut index = 0;
        while excess > 0 && index < self.entries.len() {
            if self.entries[index]
                .owner
                .is_some_and(|owner| self.selected.contains(&owner))
            {
                index += 1;
            } else {
                retired.push(self.entries.remove(index));
                excess -= 1;
            }
        }
        retired
    }
    fn remove(&mut self, matches: impl Fn(&Binding) -> bool) -> Vec<Entry> {
        self.settling.retain(|(binding, _)| !matches(binding));
        self.background.retain(|watch| !matches(&watch.binding));
        let mut retired = Vec::new();
        let mut index = 0;
        while index < self.entries.len() {
            if matches(&self.entries[index].binding) {
                retired.push(self.entries.remove(index));
            } else {
                index += 1;
            }
        }
        retired
    }
    fn insert(&mut self, entry: Entry) {
        self.entries.push(entry);
        self.wake();
    }
    /// Ask the timer to apply the policy now, starting it when needed.
    fn wake(&mut self) {
        if self.timer {
            self.dirty = true;
            pool().1.notify_all();
        } else if !self.entries.is_empty() {
            self.timer = true;
            thread::spawn(expire);
        }
    }
}
fn pool() -> &'static (Mutex<Pool>, Condvar) {
    static POOL: OnceLock<(Mutex<Pool>, Condvar)> = OnceLock::new();
    POOL.get_or_init(Default::default)
}
fn lock() -> std::sync::MutexGuard<'static, Pool> {
    pool().0.lock().unwrap_or_else(|e| e.into_inner())
}
fn expire() {
    let condvar = &pool().1;
    let mut pool = lock();
    loop {
        pool.dirty = false;
        let retired = pool.evict();
        if pool.entries.is_empty() {
            pool.timer = false;
            drop(pool);
            drop(retired);
            return;
        }
        if !retired.is_empty() {
            // An OpenCode server waits for its child as it drops.
            drop(pool);
            drop(retired);
            pool = lock();
            continue;
        }
        let next = pool
            .entries
            .iter()
            .map(|entry| entry.at + IDLE_EXPIRY)
            .min()
            .unwrap_or_else(Instant::now);
        let wait = next.saturating_duration_since(Instant::now());
        if !pool.dirty {
            pool = condvar
                .wait_timeout(pool, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}
/// Retired processes can wait for their children as they drop, so callers on
/// the UI thread never drop them inline.
fn retire(entries: Vec<Entry>) {
    if !entries.is_empty() {
        thread::spawn(move || drop(entries));
    }
}

pub fn configure(limit: usize) {
    LIMIT.store(limit.min(5), Ordering::Relaxed);
    lock().wake();
}
pub fn keep(ids: Vec<i64>) {
    let next = ids.into_iter().collect();
    let mut pool = lock();
    if pool.selected != next {
        pool.selected = next;
        pool.wake();
    }
}
/// A stdio provider process at the end of its turn, reusable for the next turn
/// with the same launch `key`.
pub(super) fn park(wire: Wire, protocol: Protocol) {
    if protocol.pi_has_background_work() && protocol.request.provider_id.is_some() {
        watch_background(wire, protocol, BACKGROUND_CEILING, BACKGROUND_SETTLE_GRACE);
        return;
    }
    if let Some(entry) = parked(wire, protocol) {
        lock().insert(entry);
    }
}
fn scrub_for_park(wire: &Wire, protocol: &mut Protocol) {
    protocol.shown.clear();
    protocol.tools.clear();
    protocol.active_compaction = None;
    protocol.claude.tools.clear();
    protocol.claude.blocks.clear();
    protocol.pi.args.clear();
    protocol.request.prompt.clear();
    protocol.request.turn.attachments.clear();
    process::attribute(wire.child.id(), None);
}
fn parked(wire: Wire, mut protocol: Protocol) -> Option<Entry> {
    if LIMIT.load(Ordering::Relaxed) == 0 || protocol.request.provider_id.is_none() {
        return None;
    }
    let key = key(&protocol.request);
    scrub_for_park(&wire, &mut protocol);
    Some(Entry {
        binding: Binding::request(&protocol.request),
        owner: protocol.request.owner,
        warm: Warm::Stdio(wire, Box::new(protocol)),
        key,
        at: Instant::now(),
    })
}
fn watch_background(mut wire: Wire, mut protocol: Protocol, ceiling: Duration, grace: Duration) {
    let key = key(&protocol.request);
    let binding = Binding::request(&protocol.request);
    scrub_for_park(&wire, &mut protocol);
    let (reclaim_tx, reclaim_rx) = mpsc::channel::<mpsc::Sender<Warm>>();
    let token = {
        let mut pool = lock();
        pool.settle_sequence += 1;
        let token = pool.settle_sequence;
        pool.background.push(BackgroundWatch {
            key,
            binding,
            token,
            reclaim: reclaim_tx,
        });
        token
    };
    let active = move || lock().background.iter().any(|watch| watch.token == token);
    thread::spawn(move || {
        let started = Instant::now();
        let mut quiet_since: Option<Instant> = None;
        let settled = loop {
            if let Ok(reply) = reclaim_rx.try_recv() {
                let owner = protocol.request.owner;
                process::attribute(wire.child.id(), owner);
                let _ = reply.send(Warm::Stdio(wire, Box::new(protocol)));
                return;
            }
            if started.elapsed() >= ceiling || !active() {
                break false;
            }
            match wire.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(bytes)) => {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        protocol.pi_observe_background(&value);
                        // Unattended extension dialogs must not deadlock a background turn.
                        if value["type"] == "extension_ui_request"
                            && matches!(
                                value["method"].as_str(),
                                Some("confirm" | "select" | "input" | "editor")
                            )
                        {
                            let _ = write_json(
                                &mut wire.stdin,
                                json!({"type":"extension_ui_response","id":value["id"],"cancelled":true}),
                            );
                        }
                    }
                }
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !matches!(wire.child.try_wait(), Ok(None)) {
                        break false;
                    }
                }
            }
            if protocol.pi_has_background_work() {
                quiet_since = None;
            } else {
                let since = *quiet_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= grace {
                    break true;
                }
            }
        };
        let entry = settled.then(|| parked(wire, protocol)).flatten();
        let mut pool = lock();
        let Some(index) = pool
            .background
            .iter()
            .position(|watch| watch.token == token)
        else {
            return;
        };
        pool.background.remove(index);
        if let Some(entry) = entry {
            pool.insert(entry);
        }
    });
}
pub(super) fn park_server(server: super::opencode::Server, request: &Request, session: &str) {
    if LIMIT.load(Ordering::Relaxed) == 0 {
        return;
    }
    process::attribute(server.child.id(), None);
    let entry = Entry {
        warm: Warm::OpenCode(server),
        key: key(request),
        binding: Binding::session(
            request.kind,
            session,
            &request.settings.account.id,
            &request.cwd,
        ),
        at: Instant::now(),
        owner: request.owner,
    };
    lock().insert(entry);
}
pub(super) fn take(key: &str) -> Option<Warm> {
    let background = {
        let mut pool = lock();
        pool.background
            .iter()
            .position(|watch| watch.key == key)
            .map(|index| pool.background.remove(index))
    };
    if let Some(watch) = background {
        let (tx, rx) = mpsc::channel();
        if watch.reclaim.send(tx).is_ok() {
            if let Ok(warm) = rx.recv_timeout(Duration::from_secs(2)) {
                return Some(warm);
            }
        }
    }
    if LIMIT.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut entry = {
        let mut pool = lock();
        let index = pool.entries.iter().position(|entry| entry.key == key)?;
        pool.entries.remove(index)
    };
    if entry.retired() {
        retire(vec![entry]);
        return None;
    }
    process::attribute(entry.warm.child().id(), entry.owner);
    Some(entry.warm)
}

/// Stop settles after the provider interrupt is written/acknowledged. Keep the
/// old pipe muted until its terminal frame before making it reusable; otherwise
/// that frame could complete a new user prompt on the same process.
pub(super) fn settle_cancelled(mut wire: Wire, mut protocol: Protocol) {
    if LIMIT.load(Ordering::Relaxed) == 0
        || (protocol.request.kind == Kind::Codex && protocol.codex.active_turn.is_none())
        || (protocol.request.kind == Kind::Claude
            && (!protocol.claude.prompt_sent || protocol.claude.pending_steers > 0))
        || (protocol.request.kind.is_acp() && protocol.acp_active_session().is_none())
    {
        return;
    }
    let binding = Binding::request(&protocol.request);
    let token = {
        let mut pool = lock();
        pool.settle_sequence += 1;
        let token = pool.settle_sequence;
        pool.settling.push((binding.clone(), token));
        token
    };
    let settling = move || {
        LIMIT.load(Ordering::Relaxed) > 0
            && lock()
                .settling
                .iter()
                .any(|(_, registered)| *registered == token)
    };
    process::attribute(wire.child.id(), None);
    thread::spawn(move || {
        let started = Instant::now();
        let settled = loop {
            if started.elapsed() >= IDLE_EXPIRY || !settling() {
                break false;
            }
            match wire.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(bytes)) => {
                    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let kind = protocol.request.kind;
                    let turn = value["params"]["turnId"]
                        .as_str()
                        .or_else(|| value["params"]["turn"]["id"].as_str());
                    let thread = value["params"]["threadId"].as_str();
                    let codex_terminal = kind == Kind::Codex
                        && matches!(
                            value["method"].as_str(),
                            Some("turn/completed" | "turn/aborted")
                        )
                        && turn.is_none_or(|id| Some(id) == protocol.codex.active_turn.as_deref())
                        && thread
                            .is_none_or(|id| Some(id) == protocol.request.provider_id.as_deref());
                    let claude_terminal = kind == Kind::Claude && super::claude_turn_result(&value);
                    if codex_terminal || claude_terminal {
                        protocol.done = true;
                        break true;
                    }
                    if kind == Kind::Codex
                        && matches!(
                            value["method"].as_str(),
                            Some("turn/completed" | "turn/aborted")
                        )
                    {
                        continue;
                    }
                    // A stopped tool may still ask for input while it
                    // unwinds. Resolve it without resurfacing a UI card.
                    if let Ok(events) = protocol.frame(value, &mut wire.stdin) {
                        for event in events {
                            let id = match event {
                                Event::Approval(approval) => Some(approval.id),
                                Event::Question(question) => Some(question.id),
                                _ => None,
                            };
                            if let Some(id) = id {
                                let _ = protocol.respond(
                                    Control {
                                        approval_instance: None,
                                        id,
                                        decision: Decision::Deny,
                                    },
                                    &mut wire.stdin,
                                );
                            }
                        }
                    }
                    if protocol.request.kind.is_pi() {
                        let _ = protocol.pi_tick(&mut wire.stdin);
                    }
                    if protocol.done {
                        break true;
                    }
                }
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !matches!(wire.child.try_wait(), Ok(None)) {
                        break false;
                    }
                    if protocol.request.kind.is_pi() {
                        let _ = protocol.pi_tick(&mut wire.stdin);
                        if protocol.done {
                            break true;
                        }
                    }
                }
            }
        };
        // Discard already-buffered trailing frames too.
        while settled && wire.rx.try_recv().is_ok() {}
        let entry = settled.then(|| parked(wire, protocol)).flatten();
        // Check and insert under one lock: a binding forgotten meanwhile must
        // not get its stopped process back.
        let mut pool = lock();
        let Some(index) = pool
            .settling
            .iter()
            .position(|(_, registered)| *registered == token)
        else {
            return;
        };
        pool.settling.remove(index);
        if let Some(entry) = entry {
            pool.insert(entry);
        }
    });
}

pub fn discard_worktree(path: &Path) {
    let root = path.to_string_lossy();
    let retired = lock().remove(|binding| {
        crate::util::paths::is_equal_or_inside(&binding.cwd.to_string_lossy(), &root)
    });
    retire(retired);
}

/// Retire every warm process of a binding and stop any stopped one settling
/// for it, whatever launch configuration it had. A rewind, an account change
/// or a cold start of the same binding all supersede them.
pub(super) fn forget(binding: &Binding) {
    let retired = lock().remove(|entry| entry == binding);
    retire(retired);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parked_keys_separate_mono_identity_and_private_storage_from_regular_sessions() {
        let mut request = Request {
            owner: None,
            kind: Kind::Codex,
            binary: PathBuf::from("codex"),
            cwd: PathBuf::from("/project"),
            prompt: "hello".into(),
            provider_id: Some("saved-thread".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let regular = key(&request);
        request.turn.mono = Some(crate::agent::MonoContext {
            mono: crate::mono::Mono {
                id: "first-mono".into(),
                ..Default::default()
            },
            root: PathBuf::from("/desktop/monos"),
            executable: PathBuf::from("monocode"),
        });
        let first = key(&request);
        assert_ne!(regular, first);
        request.turn.mono.as_mut().unwrap().mono.id = "other-mono".into();
        assert_ne!(first, key(&request));
        request.turn.mono.as_mut().unwrap().mono.id = "first-mono".into();
        request.turn.mono.as_mut().unwrap().root = PathBuf::from("/isolated/monos");
        assert_ne!(first, key(&request));
    }

    fn keyed(kind: Kind) -> Request {
        Request {
            owner: None,
            kind,
            binary: PathBuf::from("provider"),
            cwd: PathBuf::from("/project"),
            prompt: "hello".into(),
            provider_id: Some("saved-thread".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        }
    }

    #[test]
    fn what_changes_with_every_turn_never_cools_a_parked_process() {
        let mut request = keyed(Kind::Codex);
        let warm = key(&request);
        request.settings.usage_limit = Some(Default::default());
        request.settings.revision = 9;
        request.settings.model = Some("next-model".into());
        request.settings.worktree_cwd = Some("/elsewhere".into());
        request.turn.prepared_prompt = Some("with context".into());
        request.turn.turn_model = Some(Default::default());
        request.turn.mono_message_id = Some("message".into());
        request.turn.mono_sent_at = Some(1);
        request.turn.internal_message = true;
        request.turn.attachments = vec![PathBuf::from("/tmp/file.png")];
        request.turn.remote_action = Some(json!({"type": "send"}));
        request.turn.disabled_skill_paths = vec!["/skills/one".into()];
        assert_eq!(warm, key(&request));
    }

    #[test]
    fn a_claude_process_is_not_reused_after_its_mono_instructions_change() {
        let mono = |projects: &[&str]| crate::agent::MonoContext {
            mono: crate::mono::Mono {
                id: "mono".into(),
                projects: projects.iter().map(ToString::to_string).collect(),
                ..Default::default()
            },
            root: PathBuf::from("/desktop/monos"),
            executable: PathBuf::from("monocode"),
        };
        for (kind, reused) in [(Kind::Claude, false), (Kind::Codex, true)] {
            let mut request = keyed(kind);
            request.turn.mono = Some(mono(&["/one"]));
            let before = key(&request);
            request.turn.mono = Some(mono(&["/one", "/two"]));
            assert_eq!(before == key(&request), reused, "{kind:?}");
        }
    }

    /// The idle limit and the pool are process-wide, so a test that parks
    /// runs alone in a child test process. False in the parent, which has
    /// run the child and checked it.
    fn alone(test: &str) -> bool {
        const CHILD: &str = "MONOCODE_PARKED_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("provider::parked::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        false
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        let binary = dir.join("provider");
        std::fs::write(&binary, body).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }

    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > Duration::from_secs(10) {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn idle_processes_expire_on_one_timer_that_stops_with_the_pool() {
        if !alone("idle_processes_expire_on_one_timer_that_stops_with_the_pool") {
            return;
        }
        configure(2);
        let request = Request {
            owner: None,
            kind: Kind::Codex,
            binary: PathBuf::from("/bin/cat"),
            cwd: PathBuf::from("/"),
            prompt: String::new(),
            provider_id: Some("thread".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let mut command = Command::new(&request.binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let wire = Wire::spawn(&mut command, &request).unwrap();
        let nearly_expired = Instant::now()
            .checked_sub(IDLE_EXPIRY - Duration::from_millis(100))
            .unwrap();
        lock().insert(Entry {
            binding: Binding::request(&request),
            owner: None,
            key: key(&request),
            warm: Warm::Stdio(wire, Box::new(Protocol::new(request.clone()))),
            at: nearly_expired,
        });
        assert!(lock().timer);
        assert!(wait_until(|| {
            let pool = lock();
            pool.entries.is_empty() && !pool.timer
        }));
        configure(3);
        keep(vec![1]);
        assert!(!lock().timer, "an empty pool keeps no timer");
        configure(0);
    }

    #[test]
    fn a_stopped_acp_turn_settles_before_its_process_is_reused() {
        if !alone("a_stopped_acp_turn_settles_before_its_process_is_reused") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("starts");
        let binary = script(
            dir.path(),
            &format!(
                r#"#!/usr/bin/env python3
import json,os,sys
with open({:?},'a') as f: f.write(str(os.getpid())+'\n')
def send(v): print(json.dumps(v),flush=True)
def chunk(text): send({{'jsonrpc':'2.0','method':'session/update','params':{{'sessionId':'s1','update':{{'sessionUpdate':'agent_message_chunk','content':{{'type':'text','text':text}}}}}}}})
prompts=0
pending=None
for line in sys.stdin:
 v=json.loads(line)
 m=v.get('method')
 if m=='session/new': send({{'jsonrpc':'2.0','id':v['id'],'result':{{'sessionId':'s1'}}}})
 elif m=='session/prompt':
  prompts+=1
  if prompts==1:
   pending=v['id']
   chunk('old')
  else:
   chunk('new')
   send({{'jsonrpc':'2.0','id':v['id'],'result':{{'stopReason':'end_turn'}}}})
 elif m=='session/cancel':
  chunk('leftover')
  send({{'jsonrpc':'2.0','id':pending,'result':{{'stopReason':'cancelled'}}}})
 elif 'id' in v: send({{'jsonrpc':'2.0','id':v['id'],'result':{{}}}})
"#,
                trace.to_str().unwrap()
            ),
        );
        configure(1);
        let mut request = Request {
            owner: None,
            kind: Kind::Cursor,
            binary,
            cwd: dir.path().into(),
            prompt: "first".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let stopped = run(request.clone(), cancel, |events| {
            if events.iter().any(|event| matches!(event, Event::Text(_))) {
                stop.store(true, Ordering::Relaxed);
            }
            Ok(())
        });
        assert_eq!(stopped, Err("Stopped".into()));
        assert!(wait_until(|| lock().entries.len() == 1));
        request.provider_id = Some("s1".into());
        request.prompt = "second".into();
        let mut answer = String::new();
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(text) = event {
                    answer.push_str(&text);
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(answer, "new");
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 1);
        configure(0);
    }

    #[test]
    fn reuses_only_the_same_conversation_and_launch_configuration() {
        if !alone("reuses_only_the_same_conversation_and_launch_configuration") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("provider");
        let trace = dir.path().join("starts");
        std::fs::write(
            &binary,
            format!(
                r#"#!/usr/bin/env python3
import json,os,sys
with open({:?},'a') as f: f.write(str(os.getpid())+'\n')
def send(v): print(json.dumps(v),flush=True)
for line in sys.stdin:
 v=json.loads(line)
 if v.get('id')==1: send({{'id':1,'result':{{}}}})
 elif v.get('id')==2: send({{'id':2,'result':{{'thread':{{'id':'settings-thread'}}}}}})
 elif v.get('id')==3:
  send({{'method':'item/agentMessage/delta','params':{{'itemId':'answer','delta':'ok'}}}})
  send({{'method':'turn/completed','params':{{'turn':{{'status':'completed'}}}}}})
"#,
                trace.to_str().unwrap()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        configure(1);
        let mut request = Request {
            owner: None,
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        request.provider_id = Some("settings-thread".into());
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 1);
        request.model = Some("different-model".into());
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 2);
        let original = key(&request);
        request.settings.account.id = "isolated-account".into();
        assert_ne!(original, key(&request));
        request.settings.account = Default::default();
        request.cwd = dir.path().join("other");
        assert_ne!(original, key(&request));
        configure(0);
        lock().entries.clear();
    }

    #[test]
    fn parking_clears_pi_tool_args() {
        if !alone("parking_clears_pi_tool_args") {
            return;
        }
        configure(1);
        let request = Request {
            owner: None,
            kind: Kind::Pi,
            binary: PathBuf::from("/bin/cat"),
            cwd: PathBuf::from("/"),
            prompt: "hello".into(),
            provider_id: Some("pi-session".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let mut command = Command::new(&request.binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let wire = Wire::spawn(&mut command, &request).unwrap();
        let mut protocol = Protocol::new(request);
        let mut out = Vec::new();
        protocol
            .frame(
                json!({"type":"tool_execution_start","toolCallId":"t","toolName":"write","args":{"content":"large payload"}}),
                &mut out,
            )
            .unwrap();
        assert!(!protocol.pi.args.is_empty());
        let entry = parked(wire, protocol).expect("parked entry");
        let Warm::Stdio(_, parked_protocol) = &entry.warm else {
            panic!("expected stdio warm process");
        };
        assert!(
            parked_protocol.pi.args.is_empty(),
            "parked Pi protocol should not pin tool args"
        );
        retire(vec![entry]);
        configure(0);
    }

    #[test]
    fn pi_with_background_subagents_stays_alive_drains_notify_and_reclaims() {
        if !alone("pi_with_background_subagents_stays_alive_drains_notify_and_reclaims") {
            return;
        }
        // Even with idle_agents == 0, an active background subagent keeps the Pi
        // process alive and drains stdout until subagent-notify + triggered turn settle.
        configure(0);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-pi-bg");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "sleep 0.08\n",
                "echo '{\"type\":\"message_start\",\"message\":{\"role\":\"custom\",\"customType\":\"subagent-notify\",\"display\":false,\"details\":{\"runs\":[{\"runId\":\"bg-1\"}]}}}'\n",
                "echo '{\"type\":\"agent_start\"}'\n",
                "sleep 0.08\n",
                "echo '{\"type\":\"agent_settled\"}'\n",
                "sleep 30\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            owner: None,
            kind: Kind::Pi,
            binary: script,
            cwd: dir.path().into(),
            prompt: String::new(),
            provider_id: Some("pi-bg-session".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let mut command = Command::new(&request.binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let wire = Wire::spawn(&mut command, &request).unwrap();
        let mut protocol = Protocol::new(request.clone());
        let mut out = Vec::new();
        protocol
            .frame(
                json!({"type":"tool_execution_start","toolCallId":"s1","toolName":"subagent","args":{"async":true}}),
                &mut out,
            )
            .unwrap();
        protocol
            .frame(
                json!({"type":"tool_execution_end","toolCallId":"s1","toolName":"subagent","isError":false,"result":{"details":{"asyncId":"bg-1"}}}),
                &mut out,
            )
            .unwrap();
        assert!(protocol.pi_has_background_work());
        // Park with LIMIT == 1 so once the triggered turn settles, it moves into Pool.entries.
        configure(1);
        let warm_key = key(&request);
        park(wire, protocol);
        assert!(
            lock().background.iter().any(|w| w.key == warm_key),
            "process with background run should be watched instead of idling"
        );
        // Wait for subagent-notify -> agent_start -> agent_settled -> grace -> Pool.entries.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if lock().entries.iter().any(|e| e.key == warm_key) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let warm = take(&warm_key).expect("settled background process should park into pool");
        let Warm::Stdio(_, settled_protocol) = warm else {
            panic!("expected stdio warm process");
        };
        assert!(!settled_protocol.pi_has_background_work());

        // Also verify a background-watched process can be reclaimed immediately by take().
        let mut command = Command::new("/bin/cat");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let wire = Wire::spawn(&mut command, &request).unwrap();
        let mut protocol = Protocol::new(request.clone());
        protocol
            .frame(
                json!({"type":"tool_execution_start","toolCallId":"s2","toolName":"subagent","args":{"async":true}}),
                &mut out,
            )
            .unwrap();
        protocol
            .frame(
                json!({"type":"tool_execution_end","toolCallId":"s2","toolName":"subagent","isError":false,"result":{"details":{"asyncId":"bg-2"}}}),
                &mut out,
            )
            .unwrap();
        configure(0);
        park(wire, protocol);
        let reclaimed = take(&warm_key).expect("active background process should be reclaimable");
        let Warm::Stdio(_, reclaimed_protocol) = reclaimed else {
            panic!("expected stdio warm process");
        };
        assert!(reclaimed_protocol.pi_has_background_work());
        lock().entries.clear();
        lock().background.clear();
    }
}
