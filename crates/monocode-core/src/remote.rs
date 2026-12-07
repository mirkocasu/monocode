//! Remote host connections. The renderer receives machine metadata, never the
//! saved bearer credential. Workspace requests never fall back to local calls.
pub mod attachments;
pub mod commands;
pub mod protocol;
mod resolved;
pub mod sessions;
mod ssh;
pub mod ssh_askpass;
#[cfg(test)]
pub(crate) mod test_host;

use ssh::{Job, Tunnel, Tunnels};
pub use ssh::{JobView, Prompt, SshTarget};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub struct Connections {
    data_dir: PathBuf,
    store: Mutex<()>,
    /// The machine records as last read, while the file still has the same
    /// stamp: every request needs one, and another process may rewrite the file.
    machines: Mutex<Option<Cached>>,
    tunnels: Tunnels,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    /// One agent, so requests to a host reuse its connection.
    agent: ureq::Agent,
    resolved: Mutex<resolved::Resolved>,
}

struct Cached {
    stamp: Option<Stamp>,
    machines: Arc<Vec<StoredMachine>>,
}

/// Inode and status-change time tell an atomic replace or in-place rewrite
/// apart from the previous file even when size and modification time match.
#[cfg(unix)]
type Identity = (u64, i64, i64);
#[cfg(not(unix))]
type Identity = ();
type Stamp = (std::time::SystemTime, u64, Identity);

fn stamp(meta: &std::fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let identity = ();
    Some((meta.modified().ok()?, meta.len(), identity))
}

impl Connections {
    /// Uses the connection store the desktop app also reads and writes.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_owned(),
            store: Mutex::new(()),
            machines: Mutex::new(None),
            tunnels: Tunnels::default(),
            jobs: Mutex::new(HashMap::new()),
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(30))
                .build(),
            resolved: Mutex::default(),
        }
    }

    /// The saved machines, read again only when the file has changed.
    fn machines(&self) -> Result<Arc<Vec<StoredMachine>>, String> {
        let _guard = self
            .store
            .lock()
            .map_err(|_| "Connection store is locked")?;
        let path = self.store_path();
        let stamp = std::fs::metadata(&path).ok().as_ref().and_then(stamp);
        let mut cache = self
            .machines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref().filter(|cached| cached.stamp == stamp) {
            return Ok(cached.machines.clone());
        }
        let machines = Arc::new(read(&path)?);
        *cache = Some(Cached {
            stamp,
            machines: machines.clone(),
        });
        Ok(machines)
    }

    fn forget_resolved(&self, machine: &str) {
        self.resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_machine(machine);
    }

    /// Writes the machines, under the store lock the caller holds.
    fn save(&self, machines: &[StoredMachine]) -> Result<(), String> {
        *self
            .machines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        write(&self.store_path(), machines)
    }

    fn store_path(&self) -> PathBuf {
        self.data_dir.join("remote-machines.json")
    }

    pub fn machine_for_environment(&self, environment_id: &str) -> Result<Machine, String> {
        self.machines()?
            .iter()
            .find(|machine| machine.environment_id == environment_id)
            .map(StoredMachine::public)
            .ok_or_else(|| "Machine is no longer connected".into())
    }

    pub fn shutdown(&self) {
        if let Ok(jobs) = self.jobs.lock() {
            for job in jobs.values() {
                job.cancel();
            }
        }
        self.tunnels.clear();
    }
    /// Records a machine reached directly at `endpoint`, as `connect` would
    /// after pairing, for tests elsewhere in the crate.
    #[cfg(test)]
    pub(crate) fn add_test_machine(&self, id: &str, environment_id: &str, endpoint: &str) {
        let mut machines = read(&self.store_path()).unwrap();
        machines.push(StoredMachine {
            id: id.into(),
            name: id.into(),
            endpoint: endpoint.into(),
            environment_id: environment_id.into(),
            token: "t".into(),
            ssh: None,
        });
        write(&self.store_path(), &machines).unwrap();
    }
    fn job(&self, id: &str) -> Result<Arc<Job>, String> {
        self.jobs
            .lock()
            .map_err(|_| "Connection setup is unavailable")?
            .get(id)
            .cloned()
            .ok_or_else(|| "Connection setup has expired".into())
    }
}

impl std::fmt::Debug for Connections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connections")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static DEFAULT_CONNECTIONS: OnceLock<RwLock<Option<Arc<Connections>>>> = OnceLock::new();

/// Installs the shared transport used by path-based workspace services.
pub fn set_default_connections(connections: Arc<Connections>) {
    let slot = DEFAULT_CONNECTIONS.get_or_init(|| RwLock::new(None));
    *slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(connections);
}

pub fn default_connections() -> Result<Arc<Connections>, String> {
    DEFAULT_CONNECTIONS
        .get_or_init(|| RwLock::new(None))
        .read()
        .map_err(|_| "Remote connections are unavailable")?
        .clone()
        .ok_or_else(|| "Remote connections are unavailable".into())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredMachine {
    id: String,
    name: String,
    endpoint: String,
    environment_id: String,
    token: String,
    #[serde(default)]
    ssh: Option<SshTarget>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub environment_id: String,
    pub ssh: Option<SshTarget>,
}

impl StoredMachine {
    fn public(&self) -> Machine {
        Machine {
            id: self.id.clone(),
            name: self.name.clone(),
            endpoint: self.endpoint.clone(),
            environment_id: self.environment_id.clone(),
            ssh: self.ssh.clone(),
        }
    }
}

fn endpoint(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value.trim()).map_err(|_| "Enter a valid host URL")?;
    let host = url.host_str().ok_or("Host URL has no hostname")?;
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
        return Err("Use HTTPS, or an HTTP loopback address forwarded through SSH".into());
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("Host URL must contain only the scheme, hostname, and port".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn read(path: &Path) -> Result<Vec<StoredMachine>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "Remote connection store is invalid".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn write(path: &Path, machines: &[StoredMachine]) -> Result<(), String> {
    let parent = path.parent().ok_or("Missing connection directory")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(machines).map_err(|e| e.to_string())?;
    crate::util::fsx::write_private(path, &bytes).map_err(|e| e.to_string())
}

const INCOMPLETE: &str = "The host request did not complete. Retry to confirm its result.";

/// Explains a request through an SSH tunnel that was reset before any
/// response, using the forward OpenSSH refused meanwhile (`refusal`).
///
/// The refusal log is shared by every request on the tunnel, so it may belong
/// to a concurrent request. A read-only request is rewritten to name the cause.
/// A request that may change something keeps its "retry to confirm" advice,
/// because it may have reached the host before another request was refused;
/// the cause is only added as a likely reason.
fn explain_incomplete(
    error: String,
    machine: &StoredMachine,
    read_only: bool,
    refusal: impl FnOnce() -> Option<ssh::ForwardRefusal>,
) -> String {
    use ssh::ForwardRefusal;
    let Some(target) = machine.ssh.as_ref() else {
        return error;
    };
    if error != INCOMPLETE {
        return error;
    }
    let Some(refusal) = refusal() else {
        return error;
    };
    let (name, port) = (&machine.name, target.remote_port);
    if !read_only {
        let cause = match refusal {
            ForwardRefusal::NotListening => {
                format!("nothing answers on port {port}, so MonoCode Host may not be running")
            }
            ForwardRefusal::Prohibited => {
                format!("its SSH server does not allow forwarding to port {port}")
            }
            ForwardRefusal::Other(reason) => {
                format!("its SSH server could not open port {port} ({reason})")
            }
        };
        return format!("{INCOMPLETE} OpenSSH reported that on {name} {cause}.");
    }
    match refusal {
        ForwardRefusal::NotListening => format!(
            "MonoCode Host is not running on {name}. SSH connects, but nothing answers on the host's port {port}. \
             Start it on the machine with `monocode-host service install --port {port}`, then retry."
        ),
        ForwardRefusal::Prohibited => format!(
            "The SSH server on {name} does not allow forwarding to the host's port {port} \
             (OpenSSH: administratively prohibited). Allow TCP forwarding for this account \
             (`AllowTcpForwarding`, and `PermitOpen` must include 127.0.0.1:{port}), then reconnect."
        ),
        ForwardRefusal::Other(reason) => format!(
            "The SSH server on {name} could not open the host's port {port} (OpenSSH: {reason}). \
             Retry, or reconnect from Settings → Connections."
        ),
    }
}

/// Hosts split large session syncs into pieces below this cap, so it bounds
/// memory without limiting transcripts.
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

fn rpc(
    agent: &ureq::Agent,
    endpoint: &str,
    token: &str,
    environment_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut resend = commands::only_reads(method, &params);
    let payload = json!({ "version": 1, "environmentId": environment_id, "method": method, "params": params })
        .to_string();
    let response = loop {
        let response = agent
            .post(&format!("{endpoint}/rpc"))
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .send_string(&payload);
        // Hosts close keep-alive connections after 5 s idle. A request that
        // meets that close on a reused connection gets no reply; ureq sends
        // again only bodiless requests, so reads are sent again here, once.
        match &response {
            Err(ureq::Error::Transport(error)) if resend && connection_closed(error) => {
                resend = false;
            }
            _ => break response,
        }
    };
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(error)) if connection_refused(&error) => {
            return Err(
                "Machine is unreachable. Check the host and SSH tunnel, then reconnect.".into(),
            )
        }
        Err(_) => return Err(INCOMPLETE.into()),
    };
    let status = response.status();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("Host response is too large".into());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "Invalid host response")?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(format!("Host rejected request: {error}"));
    }
    if status != 200 {
        return Err(format!("Host returned HTTP {status}"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "Invalid host response".into())
}

/// Asks a host to describe itself, refusing one that speaks another protocol.
fn describe(
    agent: &ureq::Agent,
    endpoint: &str,
    token: &str,
    environment_id: Option<&str>,
) -> Result<Value, String> {
    let descriptor = rpc(
        agent,
        endpoint,
        token,
        environment_id,
        "environment.describe",
        json!({"supportedProviders":protocol::supported_providers()}),
    )?;
    if descriptor.get("protocolVersion").and_then(Value::as_u64)
        != Some(protocol::HOST_PROTOCOL_VERSION)
    {
        return Err("This host uses an incompatible protocol version".into());
    }
    Ok(descriptor)
}

/// A device token as `monocode-host pair` issues it.
fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

const MAX_NAME_CHARS: usize = 100;

fn machine_name(name: &str) -> String {
    name.chars().take(MAX_NAME_CHARS).collect()
}

/// The JSON a host script prints on its last line, after any log output.
fn script_reply(output: &str, invalid: &str) -> Result<Value, String> {
    serde_json::from_str(output.lines().last().unwrap_or("")).map_err(|_| invalid.to_owned())
}

fn reported_port(reply: &Value) -> Result<u16, String> {
    reply
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| "Host did not report a valid port".into())
}

fn io_error_is(error: &ureq::Transport, kind: impl Fn(std::io::ErrorKind) -> bool) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| kind(e.kind()))
        {
            return true;
        }
        source = error.source();
    }
    false
}

// Only a refused connection proves the local forwarding listener is gone.
// A slow request or an interrupted response says nothing about SSH health.
fn connection_refused(error: &ureq::Transport) -> bool {
    io_error_is(error, |kind| kind == std::io::ErrorKind::ConnectionRefused)
}

fn connection_closed(error: &ureq::Transport) -> bool {
    use std::io::ErrorKind;
    io_error_is(error, |kind| {
        matches!(
            kind,
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
        )
    })
}

impl Connections {
    pub fn list(&self) -> Result<Vec<Machine>, String> {
        Ok(self.machines()?.iter().map(StoredMachine::public).collect())
    }

    pub fn connect(&self, name: String, url: String, token: String) -> Result<Machine, String> {
        let endpoint = endpoint(&url)?;
        let token = token.trim().to_string();
        if !valid_token(&token) {
            return Err("Enter the device token issued by monocode-host pair".into());
        }
        let descriptor = describe(&self.agent, &endpoint, &token, None)?;
        let environment_id = descriptor
            .get("environmentId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("Host identity is missing")?
            .to_string();
        let name = if name.trim().is_empty() {
            descriptor
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Remote machine")
                .to_string()
        } else {
            machine_name(name.trim())
        };
        let _guard = self
            .store
            .lock()
            .map_err(|_| "Connection store is locked")?;
        let path = self.store_path();
        let mut machines = read(&path)?;
        let existing = machines.iter().find(|m| m.environment_id == environment_id);
        let id = existing
            .map(|m| m.id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let machine = StoredMachine {
            id: id.clone(),
            name,
            endpoint,
            environment_id,
            token,
            ssh: existing.and_then(|m| m.ssh.clone()),
        };
        machines.retain(|m| m.id != id);
        machines.push(machine.clone());
        self.save(&machines)?;
        self.forget_resolved(&id);
        Ok(machine.public())
    }

    pub fn disconnect(&self, machine_id: &str) -> Result<(), String> {
        let _guard = self
            .store
            .lock()
            .map_err(|_| "Connection store is locked")?;
        let path = self.store_path();
        let mut machines = read(&path)?;
        machines.retain(|m| m.id != machine_id);
        self.save(&machines)?;
        self.forget_resolved(machine_id);
        self.tunnels.remove(machine_id);
        Ok(())
    }

    pub fn request(
        &self,
        machine_id: &str,
        method: &str,
        mut params: Value,
    ) -> Result<Value, String> {
        if method == "environment.describe" {
            let values = params
                .as_object_mut()
                .ok_or("Invalid host descriptor parameters")?;
            values
                .entry("supportedProviders")
                .or_insert_with(|| json!(protocol::supported_providers()));
        }
        if !commands::method_supported(method) {
            return Err("Unsupported remote operation".into());
        }
        let machine = self
            .machines()?
            .iter()
            .find(|m| m.id == machine_id)
            .cloned()
            .ok_or("Machine is no longer connected")?;
        let tunnel_lease = if let Some(target) = &machine.ssh {
            Some(self.tunnels.endpoint(&machine.id, target)?)
        } else {
            None
        };
        let endpoint = tunnel_lease
            .as_ref()
            .map(|lease| lease.endpoint.as_str())
            .unwrap_or(&machine.endpoint);
        let read_only = commands::only_reads(method, &params);
        let before = tunnel_lease
            .as_ref()
            .map(ssh::TunnelLease::forward_failures);
        let response = rpc(
            &self.agent,
            endpoint,
            &machine.token,
            Some(&machine.environment_id),
            method,
            params,
        )
        .map_err(|error| {
            explain_incomplete(error, &machine, read_only, || {
                tunnel_lease
                    .as_ref()
                    .zip(before)
                    .and_then(|(lease, before)| lease.forward_refused_since(before))
            })
        });
        if response
            .as_ref()
            .err()
            .is_some_and(|error| error.starts_with("Machine is unreachable"))
        {
            if let Some(lease) = &tunnel_lease {
                self.tunnels.invalidate(&machine.id, lease);
            }
        }
        let result = response?;
        if method == "environment.describe"
            && result.get("environmentId").and_then(Value::as_str)
                != Some(machine.environment_id.as_str())
        {
            return Err("Host identity changed. Add this machine again before continuing.".into());
        }
        Ok(result)
    }
}

impl Connections {
    fn start_ssh_job(
        self: &Arc<Self>,
        target: SshTarget,
        name: String,
        existing: Option<StoredMachine>,
        upgrade: bool,
    ) -> Result<String, String> {
        let job = Job::new();
        let id = job.view().id;
        {
            let mut jobs = self
                .jobs
                .lock()
                .map_err(|_| "Connection setup is unavailable")?;
            if jobs.values().any(|job| !job.view().done) {
                return Err(
                    "Another SSH connection is being set up. Finish or cancel it first.".into(),
                );
            }
            jobs.retain(|_, job| !job.view().done);
            jobs.insert(id.clone(), job.clone());
        }
        let state = self.clone();
        std::thread::spawn(move || {
            let prepared = (|| -> Result<(StoredMachine, Tunnel), String> {
                let askpass = job.askpass()?;
                let mut target = target;
                let mut machine = if let Some(mut existing) = existing {
                    if upgrade {
                        let platform = ssh::detect_platform(&target, &job, &askpass)?;
                        job.message("Updating MonoCode Host on the machine…");
                        let output = ssh::run_script(
                            &target,
                            platform,
                            ssh::upgrade_script(platform, target.remote_port),
                            &job,
                            &askpass,
                        )?;
                        target.remote_port = reported_port(&script_reply(
                            &output,
                            "Host update returned an invalid response",
                        )?)?;
                        existing.ssh = Some(target.clone());
                    } else {
                        job.message("Reconnecting to the machine…");
                    }
                    existing
                } else {
                    let platform = ssh::detect_platform(&target, &job, &askpass)?;
                    job.message("Installing or starting MonoCode Host…");
                    let output = ssh::run_script(
                        &target,
                        platform,
                        ssh::bootstrap_script(platform),
                        &job,
                        &askpass,
                    )?;
                    target.remote_port = reported_port(&script_reply(
                        &output,
                        "Host setup returned an invalid response",
                    )?)?;
                    job.message("Pairing this desktop with the host…");
                    let pair = ssh::run_script(
                        &target,
                        platform,
                        ssh::pairing_script(platform, &ssh::device_name()),
                        &job,
                        &askpass,
                    )?;
                    let pair = script_reply(&pair, "Host pairing returned an invalid response")?;
                    let token = pair
                        .get("token")
                        .and_then(Value::as_str)
                        .filter(|s| valid_token(s))
                        .ok_or("Host returned an invalid device credential")?
                        .to_string();
                    let environment_id = pair
                        .get("environmentId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or("Host identity is missing")?
                        .to_string();
                    StoredMachine {
                        id: uuid::Uuid::new_v4().to_string(),
                        name,
                        endpoint: format!("ssh://{}", target.target),
                        environment_id,
                        token,
                        ssh: Some(target.clone()),
                    }
                };
                job.message("Opening the secure connection…");
                let tunnel = Tunnel::start(&target, Some(&job), Some(&askpass))?;
                let descriptor = describe(
                    &state.agent,
                    &format!("http://127.0.0.1:{}", tunnel.port),
                    &machine.token,
                    Some(&machine.environment_id),
                )?;
                if descriptor.get("environmentId").and_then(Value::as_str)
                    != Some(&machine.environment_id)
                {
                    return Err(
                        "Host identity changed. Remove this connection and add the machine again."
                            .into(),
                    );
                }
                if upgrade {
                    let capabilities = descriptor.get("capabilities").and_then(Value::as_array);
                    let supports = |name: &str| {
                        capabilities.is_some_and(|entries| {
                            entries.iter().any(|entry| entry.as_str() == Some(name))
                        })
                    };
                    if !supports("git.index")
                        || !supports("files.list")
                        || !supports("files.create")
                        || !supports("files.searchContent")
                    {
                        return Err("The installed host package still lacks Explorer and Changes. Install a newer MonoCode release with updated host packages.".into());
                    }
                }
                if machine.name.trim().is_empty() {
                    machine.name = machine_name(
                        descriptor
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&target.target),
                    );
                }
                Ok((machine, tunnel))
            })();
            job.complete(|| {
                let (mut machine, tunnel) = prepared?;
                let _guard = state
                    .store
                    .lock()
                    .map_err(|_| "Connection store is locked")?;
                let path = state.store_path();
                let mut machines = read(&path)?;
                if let Some(old) = machines
                    .iter()
                    .find(|m| m.environment_id == machine.environment_id)
                {
                    machine.id = old.id.clone();
                }
                machines.retain(|m| m.id != machine.id);
                machines.push(machine.clone());
                state.save(&machines)?;
                state.forget_resolved(&machine.id);
                state.tunnels.insert(machine.id.clone(), tunnel);
                Ok(machine.public())
            });
        });
        Ok(id)
    }

    pub fn ssh_begin(
        self: &Arc<Self>,
        target: String,
        name: String,
        port: Option<u16>,
    ) -> Result<String, String> {
        let target = ssh::validate_target(&target, port)?;
        self.start_ssh_job(
            SshTarget {
                target,
                port,
                remote_port: 3774,
            },
            machine_name(name.trim()),
            None,
            false,
        )
    }

    pub fn ssh_reconnect(
        self: &Arc<Self>,
        machine_id: &str,
        upgrade: bool,
    ) -> Result<String, String> {
        let machine = self
            .machines()?
            .iter()
            .find(|m| m.id == machine_id)
            .cloned()
            .ok_or("Machine is no longer connected")?;
        let target = machine
            .ssh
            .clone()
            .ok_or("This connection does not use SSH")?;
        self.start_ssh_job(target, machine.name.clone(), Some(machine), upgrade)
    }

    pub fn ssh_poll(&self, job_id: &str) -> Result<JobView, String> {
        Ok(self.job(job_id)?.view())
    }

    pub fn ssh_answer(&self, job_id: &str, prompt_id: &str, answer: String) -> Result<(), String> {
        self.job(job_id)?.answer(prompt_id, answer)
    }

    pub fn ssh_cancel(&self, job_id: &str) -> Result<(), String> {
        self.job(job_id)?.cancel();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_host::host_fixture;
    #[test]
    fn existing_store_remains_compatible_and_credentials_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-machines.json");
        std::fs::write(&path, r#"[{"id":"old","name":"server","endpoint":"https://host.example","environmentId":"env","token":"private"}]"#).unwrap();
        let connections = Connections::new(dir.path());
        let machine = connections.machine_for_environment("env").unwrap();
        assert_eq!(machine.id, "old");
        assert_eq!(machine.ssh, None);
        assert!(!serde_json::to_string(&machine).unwrap().contains("private"));
        assert!(!format!("{connections:?}").contains("private"));
        connections.disconnect("old").unwrap();
        assert!(connections.list().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn machine_records_are_read_again_only_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-machines.json");
        std::fs::write(&path, r#"[{"id":"old","name":"server","endpoint":"https://host.example","environmentId":"env","token":"private"}]"#).unwrap();
        let connections = Connections::new(dir.path());
        let first = connections.machines().unwrap();
        assert!(Arc::ptr_eq(&first, &connections.machines().unwrap()));
        assert_eq!(
            connections.machine_for_environment("env").unwrap().id,
            "old"
        );
        assert!(Arc::ptr_eq(&first, &connections.machines().unwrap()));
        std::fs::write(&path, "[]").unwrap();
        let changed = connections.machines().unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(changed.is_empty());
        connections
            .connect("".into(), "http://127.0.0.1:9".into(), "a".repeat(43))
            .unwrap_err();
        assert!(Arc::ptr_eq(&changed, &connections.machines().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn a_same_size_replace_within_one_mtime_tick_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-machines.json");
        let record = |name: &str| {
            format!(
                r#"[{{"id":"old","name":"{name}","endpoint":"https://host.example","environmentId":"env","token":"private"}}]"#
            )
        };
        std::fs::write(&path, record("first")).unwrap();
        let connections = Connections::new(dir.path());
        assert_eq!(connections.list().unwrap()[0].name, "first");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let staged = dir.path().join("staged.json");
        std::fs::write(&staged, record("other")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&staged, &path).unwrap();
        assert_eq!(connections.list().unwrap()[0].name, "other");
    }

    #[test]
    fn requests_to_one_host_share_a_connection() {
        let (url, connections, server) = test_host::keep_alive_host(vec![
            json!({ "result": { "protocolVersion": 1, "environmentId": "env", "name": "Server" }}),
            json!({ "result": { "projects": [] } }),
            json!({ "result": { "projects": [] } }),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let client = Connections::new(dir.path());
        let machine = client.connect("".into(), url, "a".repeat(43)).unwrap();
        for _ in 0..2 {
            client
                .request(&machine.id, "projects.list", json!({}))
                .unwrap();
        }
        server.join().unwrap();
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn describe_reply() -> Value {
        json!({ "result": { "protocolVersion": 1, "environmentId": "env", "name": "Server" }})
    }

    #[test]
    fn a_read_that_meets_the_hosts_idle_close_is_sent_again() {
        let listed = json!({ "result": [] });
        let (url, requests, server) =
            test_host::closing_host(vec![vec![Some(describe_reply()), None], vec![Some(listed)]]);
        let dir = tempfile::tempdir().unwrap();
        let client = Connections::new(dir.path());
        let machine = client.connect("".into(), url, "a".repeat(43)).unwrap();
        let sessions = client
            .request(&machine.id, "sessions.list", json!({"projectId":"p"}))
            .unwrap();
        assert_eq!(sessions, json!([]));
        server.join().unwrap();
        let methods: Vec<_> = requests
            .try_iter()
            .map(|request| request.payload["method"].clone())
            .collect();
        assert_eq!(
            methods,
            ["environment.describe", "sessions.list", "sessions.list"]
        );
    }

    #[test]
    fn a_change_that_meets_the_hosts_idle_close_is_not_sent_again() {
        let changed = json!({ "result": {} });
        let (url, requests, server) = test_host::closing_host(vec![
            vec![Some(describe_reply()), None],
            vec![None],
            vec![Some(changed)],
        ]);
        let dir = tempfile::tempdir().unwrap();
        let client = Connections::new(dir.path());
        let machine = client
            .connect("".into(), url.clone(), "a".repeat(43))
            .unwrap();
        let error = client
            .request(
                &machine.id,
                "sessions.update",
                json!({"sessionId":"s","pinned":true}),
            )
            .unwrap_err();
        assert!(error.contains("did not complete"), "{error}");
        let error = client
            .request(
                &machine.id,
                "workspace.run",
                json!({"command":"git_commit","args":{}}),
            )
            .unwrap_err();
        assert!(error.contains("did not complete"), "{error}");
        let methods: Vec<_> = requests
            .try_iter()
            .map(|request| request.payload["method"].clone())
            .collect();
        assert_eq!(
            methods,
            ["environment.describe", "sessions.update", "workspace.run"]
        );
        // Frees the server, which still waits for its last connection.
        drop(std::net::TcpStream::connect(url.trim_start_matches("http://")).unwrap());
        server.join().unwrap();
    }

    #[test]
    fn connecting_same_host_keeps_identity_and_scopes_authenticated_requests() {
        let descriptor =
            json!({ "result": { "protocolVersion": 1, "environmentId": "env", "name": "Server" }});
        let (url, requests, server) = host_fixture(vec![
            descriptor.clone(),
            descriptor,
            json!({ "result": { "projects": [] } }),
            json!({ "result": { "protocolVersion": 1, "environmentId": "replacement" } }),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::new(dir.path());
        let token = "a".repeat(43);
        let first = connections
            .connect("".into(), url.clone(), token.clone())
            .unwrap();
        assert_eq!(first.name, "Server");
        let second = connections
            .connect(" New name ".into(), url, token.clone())
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.name, "New name");
        assert_eq!(connections.list().unwrap().len(), 1);
        assert_eq!(
            connections
                .request(&first.id, "projects.list", json!({}))
                .unwrap(),
            json!({ "projects": [] })
        );
        let error = connections
            .request(&first.id, "environment.describe", json!({}))
            .unwrap_err();
        assert!(error.starts_with("Host identity changed"));
        server.join().unwrap();
        let requests: Vec<_> = requests.iter().collect();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert!(request.headers.starts_with("POST /rpc HTTP/1.1"));
            assert!(request
                .headers
                .contains(&format!("Authorization: Bearer {token}")));
            assert_eq!(request.payload["version"], 1);
        }
        assert_eq!(requests[0].payload["environmentId"], Value::Null);
        assert_eq!(requests[2].payload["environmentId"], "env");
        assert_eq!(requests[2].payload["method"], "projects.list");
        assert!(requests[3].payload["params"]["supportedProviders"]
            .as_array()
            .unwrap()
            .contains(&json!("devin")));
    }

    #[test]
    fn incompatible_pairing_does_not_create_a_machine() {
        let (url, _, server) = host_fixture(vec![
            json!({ "result": { "protocolVersion": 2, "environmentId": "env" } }),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::new(dir.path());
        assert!(connections
            .connect("".into(), url, "a".repeat(43))
            .unwrap_err()
            .contains("incompatible"));
        server.join().unwrap();
        assert!(connections.list().unwrap().is_empty());
        assert!(!dir.path().join("remote-machines.json").exists());
    }

    #[test]
    fn invalid_store_and_unknown_remote_operations_never_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::new(dir.path());
        assert_eq!(
            connections
                .request("missing", "git.arbitrary", json!({}))
                .unwrap_err(),
            "Unsupported remote operation"
        );
        assert_eq!(
            connections
                .request("missing", "sessions.list", json!({}))
                .unwrap_err(),
            "Machine is no longer connected"
        );
        std::fs::write(connections.store_path(), "invalid").unwrap();
        assert!(connections.list().is_err());
        assert!(connections.disconnect("missing").is_err());
        assert_eq!(
            std::fs::read_to_string(connections.store_path()).unwrap(),
            "invalid"
        );
    }

    #[test]
    fn a_refused_ssh_forward_says_the_host_is_not_running() {
        use std::{net::TcpListener, thread, time::Duration};
        // OpenSSH accepts the local connection, then resets it when the host
        // port refuses. The client sees an incomplete request, not a refusal.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            // Read-only requests retry once on connection close; reset both attempts.
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 1]);
                drop(stream);
            }
        });
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(5))
            .timeout_write(Duration::from_secs(5))
            .build();
        let error = rpc(
            &agent,
            &url,
            "t",
            Some("env"),
            "environment.describe",
            json!({}),
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(error, INCOMPLETE);
        let machine = |ssh| StoredMachine {
            id: "m".into(),
            name: "VPS".into(),
            endpoint: "ssh://vps".into(),
            environment_id: "env".into(),
            token: String::new(),
            ssh,
        };
        let tunneled = machine(Some(SshTarget {
            target: "vps".into(),
            port: None,
            remote_port: 3774,
        }));
        use ssh::ForwardRefusal::{NotListening, Other, Prohibited};
        let explain = |error: &str, machine: &StoredMachine, method, refusal| {
            explain_incomplete(
                error.into(),
                machine,
                commands::only_reads(method, &json!({})),
                || refusal,
            )
        };
        let explained = explain(
            &error,
            &tunneled,
            "environment.describe",
            Some(NotListening),
        );
        assert!(
            explained.starts_with("MonoCode Host is not running on VPS.")
                && explained.contains("port 3774")
                && explained.contains("service install --port 3774")
                && !explained.contains("Retry to confirm"),
            "{explained}"
        );
        // A server that forbids the forward says nothing about the host.
        let explained = explain(&error, &tunneled, "sessions.list", Some(Prohibited));
        assert!(
            explained.contains("does not allow forwarding to the host's port 3774")
                && explained.contains("AllowTcpForwarding")
                && !explained.contains("not running"),
            "{explained}"
        );
        let explained = explain(
            &error,
            &tunneled,
            "models.list",
            Some(Other("resource shortage".into())),
        );
        assert!(
            explained.contains("resource shortage") && !explained.contains("not running"),
            "{explained}"
        );
        // A request that may have changed something keeps its retry advice:
        // the refusal may belong to another request on the same tunnel.
        for method in ["commands.dispatch", "sessions.update", "sessions.delete"] {
            let explained = explain(&error, &tunneled, method, Some(NotListening));
            assert!(
                explained.starts_with(INCOMPLETE)
                    && explained.contains("MonoCode Host may not be running"),
                "{method}: {explained}"
            );
        }
        // Without OpenSSH's proof the result stays unknown, so keep the retry advice.
        assert_eq!(
            explain(&error, &tunneled, "environment.describe", None),
            INCOMPLETE
        );
        assert_eq!(
            explain(
                &error,
                &machine(None),
                "environment.describe",
                Some(NotListening)
            ),
            INCOMPLETE
        );
        assert_eq!(
            explain(
                "Host returned HTTP 500",
                &tunneled,
                "environment.describe",
                Some(NotListening)
            ),
            "Host returned HTTP 500"
        );
    }

    /// `Connections::request` through a tunnel: OpenSSH's refusal line
    /// arriving after the reset is attributed to the request, by reason and
    /// method, and a refusal from before the request is not.
    #[cfg(unix)]
    #[test]
    fn a_tunneled_request_reads_the_refusal_openssh_logs_for_it() {
        use std::{io::Write as _, net::TcpListener, thread};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stderr, mut openssh) = std::io::pipe().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::new(dir.path());
        write(
            &connections.store_path(),
            &[StoredMachine {
                id: "m".into(),
                name: "VPS".into(),
                endpoint: "ssh://vps".into(),
                environment_id: "env".into(),
                token: "t".into(),
                ssh: Some(SshTarget {
                    target: "vps".into(),
                    port: None,
                    remote_port: 3774,
                }),
            }],
        )
        .unwrap();
        connections
            .tunnels
            .insert("m".into(), Tunnel::for_test(port, stderr));
        // A refusal logged before the request belongs to an earlier one.
        writeln!(
            openssh,
            "channel 1: open failed: connect failed: Connection refused"
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        // Each accepted connection is reset, then OpenSSH logs `lines[i]`.
        // Read-only methods retry once on close (2 attempts); commands.dispatch does 1.
        let rounds = [
            (2, None),
            (
                2,
                Some("channel 2: open failed: connect failed: Connection refused"),
            ),
            (
                2,
                Some("channel 3: open failed: administratively prohibited: open failed"),
            ),
            (
                1,
                Some("channel 4: open failed: connect failed: Connection refused"),
            ),
        ];
        let server = thread::spawn(move || {
            for (attempts, line) in rounds {
                for attempt in 0..attempts {
                    let (mut stream, _) = listener.accept().unwrap();
                    let _ = stream.read(&mut [0; 1]);
                    drop(stream);
                    if attempt + 1 == attempts {
                        if let Some(line) = line {
                            writeln!(openssh, "{line}").unwrap();
                        }
                    }
                }
            }
        });
        let request = |method| connections.request("m", method, json!({})).unwrap_err();
        assert_eq!(request("sessions.list"), INCOMPLETE);
        let error = request("sessions.list");
        assert!(
            error.starts_with("MonoCode Host is not running on VPS."),
            "{error}"
        );
        let error = request("environment.describe");
        assert!(
            error.contains("does not allow forwarding") && !error.contains("not running"),
            "{error}"
        );
        let error = request("commands.dispatch");
        assert!(
            error.starts_with(INCOMPLETE) && error.contains("may not be running"),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_slow_host_does_not_look_like_a_dead_tunnel() {
        use std::{net::TcpListener, thread, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (release, released) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = released.recv();
        });
        let error = ureq::get(&url)
            .timeout(Duration::from_millis(50))
            .call()
            .unwrap_err();
        let ureq::Error::Transport(error) = error else {
            panic!("Expected a timeout")
        };
        assert!(!connection_refused(&error));
        drop(release);
        server.join().unwrap();
        // A freed ephemeral port can be claimed by another parallel fixture.
        // Exercise ureq's actual wrapped I/O source without that port race.
        let error = ureq::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        let ureq::Error::Transport(error) = error else {
            panic!("Expected a refused connection")
        };
        assert!(connection_refused(&error));
    }

    #[test]
    fn endpoints_require_an_encrypted_route_and_no_embedded_secrets() {
        assert_eq!(
            endpoint("http://127.0.0.1:3774/").unwrap(),
            "http://127.0.0.1:3774"
        );
        assert!(endpoint("http://[::1]:3774").is_ok());
        assert!(endpoint("https://host.example").is_ok());
        for url in [
            "http://192.168.1.5:3774",
            "file:///tmp/socket",
            "https://user:secret@host.example",
            "https://host.example/rpc",
            "https://host.example?token=secret",
            "https://host.example#secret",
        ] {
            assert!(endpoint(url).is_err(), "{url}");
        }
    }
    #[test]
    fn public_machine_metadata_never_contains_the_token() {
        let stored = StoredMachine {
            id: "id".into(),
            name: "server".into(),
            endpoint: "https://host.example".into(),
            environment_id: "env".into(),
            token: "secret".into(),
            ssh: None,
        };
        let value = serde_json::to_string(&stored.public()).unwrap();
        assert!(!value.contains("secret"));
        assert!(!value.contains("token"));
    }
}
