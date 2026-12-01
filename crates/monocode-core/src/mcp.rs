use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::accounts::Profile;
use crate::provider::Kind;
use crate::util::env::{expand_home, home, xdg_config_home};

mod edit;

/// A tool whose MCP servers Monocode lists and adds. Claude Desktop keeps a
/// config file but has no CLI, so it is not a provider [`Kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Provider {
    #[serde(rename = "claude")]
    Claude,
    #[serde(rename = "claude_desktop")]
    ClaudeDesktop,
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "cursor")]
    Cursor,
    #[serde(rename = "opencode")]
    OpenCode,
}

impl Provider {
    pub const ALL: [Self; 5] = [
        Self::Claude,
        Self::ClaudeDesktop,
        Self::Codex,
        Self::Cursor,
        Self::OpenCode,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::ClaudeDesktop => "claude_desktop",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::OpenCode => "opencode",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "Claude Desktop",
            provider => provider.kind().label(),
        }
    }

    /// The provider family, whose icon this one shows.
    pub fn kind(self) -> Kind {
        match self {
            Self::Claude | Self::ClaudeDesktop => Kind::Claude,
            Self::Codex => Kind::Codex,
            Self::Cursor => Kind::Cursor,
            Self::OpenCode => Kind::OpenCode,
        }
    }

    /// The CLI that signs in to this provider's servers.
    fn cli(self) -> Option<Kind> {
        (self != Self::ClaudeDesktop).then(|| self.kind())
    }

    /// Where a server can be added, the default first.
    pub fn scopes(self) -> &'static [Scope] {
        match self {
            Self::Claude => &[Scope::Local, Scope::Project, Scope::User],
            Self::Codex | Self::ClaudeDesktop => &[Scope::User],
            Self::Cursor | Self::OpenCode => &[Scope::Project, Scope::User],
        }
    }

    /// Whether a server with this transport can be signed in to from here.
    pub fn can_sign_in(self, transport: &str) -> bool {
        self.cli().is_some()
            && !transport.is_empty()
            && !matches!(transport, "stdio" | "local" | "ws")
    }

    /// Only Claude's CLI removes servers; the others are edited in their files.
    pub fn can_remove(self) -> bool {
        self == Self::Claude
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Local,
    Project,
    User,
}

impl Scope {
    pub const ALL: [Self; 3] = [Self::Local, Self::Project, Self::User];

    pub fn id(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Project => "project",
            Self::User => "user",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Project => "Project",
            Self::User => "User",
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// The accounts a project runs Claude and Codex with. Their CLIs and config
/// files are where its servers live.
#[derive(Clone, Debug, Default)]
pub struct Accounts {
    pub claude: Profile,
    pub codex: Profile,
}

impl Accounts {
    fn profile(&self, kind: Kind) -> Option<&Profile> {
        match kind {
            Kind::Claude => Some(&self.claude),
            Kind::Codex => Some(&self.codex),
            _ => None,
        }
    }

    fn apply(&self, kind: Kind, command: &mut std::process::Command) -> Result<(), String> {
        match self.profile(kind) {
            Some(profile) => profile.apply(kind, command),
            None => Ok(()),
        }
    }

    /// Claude keeps `.claude.json` in its config folder when one is set, and
    /// in the home folder otherwise.
    fn claude_json(&self, home: &Path, config_dir: Option<PathBuf>) -> Result<PathBuf, String> {
        Ok(self
            .claude
            .directory(Kind::Claude)?
            .or(config_dir)
            .unwrap_or_else(|| home.to_path_buf())
            .join(".claude.json"))
    }
}

/// OpenCode reads its user config through xdg-basedir on every platform.
fn opencode_user_dir() -> Result<PathBuf, String> {
    xdg_config_home()
        .map(|dir| dir.join("opencode"))
        .ok_or_else(|| "Home directory not found".into())
}

fn claude_desktop_config(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Application Support/Claude/claude_desktop_config.json")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
            .join("Claude/claude_desktop_config.json")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        home.join(".config/Claude/claude_desktop_config.json")
    }
}

fn check_name(provider: Provider, name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err("Server name cannot be empty or contain control characters".into());
    }
    if provider != Provider::OpenCode
        && !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Server name must use letters, numbers, hyphens, or underscores".into());
    }
    Ok(())
}

fn server_from_json(
    provider: Provider,
    name: &str,
    config: &str,
) -> Result<(String, Value), String> {
    let value: Value = serde_json::from_str(config).map_err(|e| format!("Invalid JSON: {e}"))?;
    let (name, mut server) = if let Some(servers) = value.get("mcpServers") {
        let servers = servers.as_object().ok_or("mcpServers must be an object")?;
        if servers.len() != 1 {
            return Err("Add one server at a time".into());
        }
        let (server_name, server) = servers.iter().next().unwrap();
        if !name.trim().is_empty() && name.trim() != server_name {
            return Err("Name does not match the mcpServers entry".into());
        }
        (server_name.clone(), server.clone())
    } else {
        (name.trim().to_owned(), value)
    };
    check_name(provider, &name)?;
    if !server.is_object() {
        return Err("Server configuration must be an object".into());
    }
    if provider == Provider::OpenCode {
        if let Some(parts) = server.get("command").and_then(Value::as_array) {
            let parts = parts
                .iter()
                .map(|part| {
                    part.as_str()
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("OpenCode command must contain non-empty strings")?;
            let (command, args) = parts
                .split_first()
                .ok_or("OpenCode command cannot be empty")?;
            let object = server.as_object_mut().unwrap();
            if object.contains_key("args") {
                return Err("Use either a command array or separate args".into());
            }
            object.insert("command".into(), Value::String(command.clone()));
            object.insert("args".into(), serde_json::json!(args));
        }
    }
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let url = server
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if command == url {
        return Err("Server needs either a command or a URL".into());
    }
    Ok((name, server))
}

/// Add the server `config` describes (one server, or an `mcpServers` map
/// holding one) to `provider` at `scope` for the project at `cwd`.
pub fn add(
    cwd: &str,
    accounts: &Accounts,
    provider: Provider,
    scope: Scope,
    name: &str,
    config: &str,
) -> Result<(), String> {
    let (name, server) = server_from_json(provider, name, config)?;
    let home = home().ok_or("Home directory not found")?;
    let project = expand_home(cwd);
    if !project.is_dir() {
        return Err("Project directory does not exist".into());
    }
    if !provider.scopes().contains(&scope) {
        return Err("Unsupported scope for this provider".into());
    }
    match provider {
        Provider::Cursor => {
            let root = if scope == Scope::User {
                &home
            } else {
                &project
            };
            write_json_server(&root.join(".cursor/mcp.json"), &name, server)
        }
        Provider::ClaudeDesktop => {
            if server.get("command").is_none() {
                return Err("Claude Desktop local configuration requires a command".into());
            }
            write_json_server(&claude_desktop_config(&home), &name, server)
        }
        Provider::OpenCode => {
            let major = opencode_major_version(cwd)?;
            let override_path = std::env::var_os("OPENCODE_CONFIG").map(PathBuf::from);
            let path = opencode_config_path(
                &opencode_user_dir()?,
                &project,
                scope,
                override_path.as_deref(),
            );
            write_opencode_server(&path, &name, server, major)
        }
        Provider::Claude | Provider::Codex => {
            let args = add_args(provider, scope, &name, &server)?;
            run_cli(provider, accounts, args, cwd, Duration::from_secs(30)).map(drop)
        }
    }
}

fn opencode_config_path(
    user_dir: &Path,
    project: &Path,
    scope: Scope,
    override_path: Option<&Path>,
) -> PathBuf {
    if scope == Scope::User {
        if let Some(path) = override_path {
            return path.to_path_buf();
        }
    }
    let directory = if scope == Scope::User {
        user_dir.to_path_buf()
    } else {
        project.to_path_buf()
    };
    let candidates: &[&str] = if scope == Scope::User {
        &["opencode.json", "opencode.jsonc"]
    } else {
        &[
            "opencode.json",
            "opencode.jsonc",
            ".opencode/opencode.json",
            ".opencode/opencode.jsonc",
        ]
    };
    candidates
        .iter()
        .map(|name| directory.join(name))
        .find(|path| path.exists())
        .unwrap_or_else(|| directory.join("opencode.json"))
}

fn normalize_opencode_server(server: Value, major: u32) -> Result<Value, String> {
    let mut object = server
        .as_object()
        .ok_or("Server configuration must be an object")?
        .clone();
    let local = object.get("command").is_some();
    let allowed: &[&str] = if local {
        &[
            "type",
            "command",
            "args",
            "env",
            "environment",
            "enabled",
            "disabled",
            "cwd",
            "timeout",
            "codemode",
            "protocol",
        ]
    } else {
        &[
            "type", "url", "headers", "enabled", "disabled", "oauth", "timeout", "codemode",
            "protocol",
        ]
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("OpenCode configuration cannot preserve '{key}'"));
    }
    let kind = object
        .remove("type")
        .and_then(|value| value.as_str().map(str::to_owned));
    if local {
        if !matches!(kind.as_deref(), None | Some("stdio") | Some("local")) {
            return Err("OpenCode local server type must be local".into());
        }
        let command = object
            .remove("command")
            .ok_or("Local server needs a command")?;
        let mut parts = if let Some(command) = command.as_str() {
            vec![Value::String(command.to_owned())]
        } else {
            command
                .as_array()
                .cloned()
                .ok_or("OpenCode command must be an array or string")?
        };
        if let Some(args) = object.remove("args") {
            parts.extend(
                args.as_array()
                    .ok_or("args must be an array")?
                    .iter()
                    .cloned(),
            );
        }
        if parts.is_empty()
            || parts
                .iter()
                .any(|part| part.as_str().is_none_or(str::is_empty))
        {
            return Err("OpenCode command must contain non-empty strings".into());
        }
        if object.contains_key("env") && object.contains_key("environment") {
            return Err("Use either env or environment".into());
        }
        if let Some(environment) = object
            .remove("env")
            .or_else(|| object.remove("environment"))
        {
            let values = environment
                .as_object()
                .ok_or("environment must be an object")?;
            if values.values().any(|value| !value.is_string()) {
                return Err("environment values must be strings".into());
            }
            object.insert("environment".into(), environment);
        }
        object.insert("command".into(), Value::Array(parts));
        object.insert("type".into(), Value::String("local".into()));
    } else {
        if !matches!(
            kind.as_deref(),
            None | Some("http") | Some("sse") | Some("remote")
        ) {
            return Err("OpenCode remote server type must be remote".into());
        }
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .ok_or("Remote server needs a URL")?;
        let parsed = url::Url::parse(url).map_err(|_| "Invalid server URL")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("MCP URL must use HTTP or HTTPS".into());
        }
        object.insert("type".into(), Value::String("remote".into()));
    }
    if major == 1 {
        if let Some(disabled) = object.remove("disabled") {
            object.insert(
                "enabled".into(),
                Value::Bool(!disabled.as_bool().ok_or("disabled must be a boolean")?),
            );
        }
    } else if let Some(enabled) = object.remove("enabled") {
        object.insert(
            "disabled".into(),
            Value::Bool(!enabled.as_bool().ok_or("enabled must be a boolean")?),
        );
    }
    Ok(Value::Object(object))
}

fn is_opencode_timeout_settings(value: &Value) -> bool {
    value.as_object().is_some_and(|timeouts| {
        timeouts.iter().all(|(key, value)| {
            matches!(key.as_str(), "startup" | "catalog" | "execution")
                && value
                    .as_f64()
                    .is_some_and(|milliseconds| milliseconds > 0.0 && milliseconds.fract() == 0.0)
        })
    })
}

fn write_opencode_server(path: &Path, name: &str, server: Value, major: u32) -> Result<(), String> {
    let server = normalize_opencode_server(server, major)?;
    write_json_config(path, |root| {
        let object = root
            .as_object_mut()
            .ok_or("Existing config must be a JSON object")?;
        let mcp = object.entry("mcp").or_insert_with(|| serde_json::json!({}));
        let mcp = mcp
            .as_object_mut()
            .ok_or("Existing mcp must be an object")?;
        let servers = if major == 1 {
            if mcp
                .get("servers")
                .and_then(Value::as_object)
                .is_some_and(|nested| nested.values().all(Value::is_object))
            {
                return Err("Existing OpenCode config uses the 2.x MCP layout".into());
            }
            mcp
        } else {
            if mcp.iter().any(|(key, value)| {
                key != "servers"
                    && value.is_object()
                    && !(key == "timeout" && is_opencode_timeout_settings(value))
            }) {
                return Err("Existing OpenCode config uses the 1.x MCP layout".into());
            }
            mcp.entry("servers")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .ok_or("Existing mcp.servers must be an object")?
        };
        if servers.contains_key(name) {
            return Err(format!("{name} is already configured in this file"));
        }
        servers.insert(name.to_owned(), server);
        Ok(())
    })
}

fn write_json_server(path: &Path, name: &str, server: Value) -> Result<(), String> {
    write_json_config(path, |root| {
        let object = root
            .as_object_mut()
            .ok_or("Existing config must be a JSON object")?;
        let servers = object
            .entry("mcpServers")
            .or_insert_with(|| serde_json::json!({}));
        let servers = servers
            .as_object_mut()
            .ok_or("Existing mcpServers must be an object")?;
        if servers.contains_key(name) {
            return Err(format!("{name} is already configured in this file"));
        }
        servers.insert(name.to_owned(), server);
        Ok(())
    })
}

/// Add to a config file through `update`, under a lock beside it. A symlink
/// is followed so the file it points to changes, and a file with comments or
/// trailing commas is edited in place so they survive.
fn write_json_config(
    path: &Path,
    update: impl FnOnce(&mut Value) -> Result<(), String>,
) -> Result<(), String> {
    let parent = path.parent().ok_or("Invalid config path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // The lock stays beside the link, out of the folder it points into.
    let lock_path = parent.join(format!(
        ".{}.lock",
        path.file_name()
            .and_then(|part| part.to_str())
            .unwrap_or("mcp")
    ));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = if path.exists() {
        Some(std::fs::read_to_string(&path).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let mut root: Value = match &raw {
        Some(raw) => crate::util::jsonc::parse(raw)
            .map_err(|e| format!("Existing config is invalid JSON: {e}"))?,
        None => serde_json::json!({}),
    };
    let before = root.clone();
    update(&mut root)?;
    let encoded = match raw {
        Some(raw) if serde_json::from_str::<Value>(&raw).is_err() => {
            edit::added_member(&before, &root)
                .and_then(|(at, key, value)| edit::insert_member(&raw, &at, &key, &value))
                .filter(|edited| crate::util::jsonc::parse(edited).ok().as_ref() == Some(&root))
                .ok_or("Could not add the server without rewriting this file's comments")?
                .into_bytes()
        }
        _ => serde_json::to_vec_pretty(&root).map_err(|e| e.to_string())?,
    };
    crate::util::fsx::write_private(&path, &encoded).map_err(|e| e.to_string())
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnection {
    pub provider: Provider,
    pub name: String,
    pub scope: Scope,
    pub config_path: String,
    pub transport: String,
    pub enabled: bool,
}

/// Every server configured for the project at `cwd`, from the files each
/// provider reads for it and for `accounts`.
pub fn discover(cwd: &str, accounts: &Accounts) -> Result<Vec<McpConnection>, String> {
    let home = home().ok_or("Home directory not found")?;
    let claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let opencode_config = std::env::var_os("OPENCODE_CONFIG").map(PathBuf::from);
    Ok(discover_in(&Locations {
        claude_json: accounts.claude_json(&home, claude_config_dir)?,
        codex_home: accounts.codex.home(Kind::Codex)?,
        desktop_config: claude_desktop_config(&home),
        opencode_user_dir: opencode_user_dir()?,
        opencode_config,
        project: expand_home(cwd),
        home,
    }))
}

struct Locations {
    home: PathBuf,
    project: PathBuf,
    claude_json: PathBuf,
    codex_home: PathBuf,
    desktop_config: PathBuf,
    opencode_user_dir: PathBuf,
    opencode_config: Option<PathBuf>,
}

fn discover_in(at: &Locations) -> Vec<McpConnection> {
    let mut connections = Vec::new();
    if let Some(config) = crate::accounts::claude_json::read(&at.claude_json) {
        add_json_servers(
            &mut connections,
            Provider::Claude,
            Scope::User,
            &at.claude_json,
            config.get("mcpServers"),
        );
        for key in claude_project_keys(&at.project) {
            add_json_servers(
                &mut connections,
                Provider::Claude,
                Scope::Local,
                &at.claude_json,
                config
                    .get("projects")
                    .and_then(|projects| projects.get(&key))
                    .and_then(|entry| entry.get("mcpServers")),
            );
        }
    }
    let cursor = at.home.join(".cursor/mcp.json");
    add_json_file(
        &mut connections,
        Provider::Cursor,
        Scope::User,
        &cursor,
        "mcpServers",
    );
    add_json_file(
        &mut connections,
        Provider::ClaudeDesktop,
        Scope::User,
        &at.desktop_config,
        "mcpServers",
    );
    add_toml_file(
        &mut connections,
        Provider::Codex,
        Scope::User,
        &at.codex_home.join("config.toml"),
    );

    for file in ["opencode.json", "opencode.jsonc"] {
        add_json_file(
            &mut connections,
            Provider::OpenCode,
            Scope::User,
            &at.opencode_user_dir.join(file),
            "mcp",
        );
    }
    if let Some(custom) = &at.opencode_config {
        add_json_file(
            &mut connections,
            Provider::OpenCode,
            Scope::User,
            custom,
            "mcp",
        );
    }

    // Project configuration is inherited from parent directories. Stop at the
    // repository boundary so an unrelated parent project is not shown.
    for directory in at.project.ancestors() {
        if directory == at.home {
            break;
        }
        add_json_file(
            &mut connections,
            Provider::Claude,
            Scope::Project,
            &directory.join(".mcp.json"),
            "mcpServers",
        );
        add_json_file(
            &mut connections,
            Provider::Cursor,
            Scope::Project,
            &directory.join(".cursor/mcp.json"),
            "mcpServers",
        );
        add_toml_file(
            &mut connections,
            Provider::Codex,
            Scope::Project,
            &directory.join(".codex/config.toml"),
        );
        for file in [
            "opencode.json",
            "opencode.jsonc",
            ".opencode/opencode.json",
            ".opencode/opencode.jsonc",
        ] {
            add_json_file(
                &mut connections,
                Provider::OpenCode,
                Scope::Project,
                &directory.join(file),
                "mcp",
            );
        }
        if directory.join(".git").exists() {
            break;
        }
    }
    connections.sort_by(|a, b| {
        (a.provider, &a.name, a.scope, &a.config_path).cmp(&(
            b.provider,
            &b.name,
            b.scope,
            &b.config_path,
        ))
    });
    connections.dedup_by(|a, b| {
        (a.provider, &a.name, a.scope, &a.config_path)
            == (b.provider, &b.name, b.scope, &b.config_path)
    });
    connections
}

/// The keys Claude may file `project` under in `.claude.json`: the path as
/// given, the resolved path its process sees as cwd, and that path's
/// repository root.
fn claude_project_keys(project: &Path) -> Vec<String> {
    let mut keys = vec![project.to_string_lossy().into_owned()];
    if let Ok(resolved) = project.canonicalize() {
        let root = resolved
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .map(Path::to_path_buf);
        for path in [Some(resolved), root].into_iter().flatten() {
            let key = path.to_string_lossy().into_owned();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

fn add_json_file(
    connections: &mut Vec<McpConnection>,
    provider: Provider,
    scope: Scope,
    path: &Path,
    key: &str,
) {
    if let Some(config) = read_json(path) {
        add_json_servers(connections, provider, scope, path, config.get(key));
    }
}

fn add_json_servers(
    connections: &mut Vec<McpConnection>,
    provider: Provider,
    scope: Scope,
    path: &Path,
    servers: Option<&Value>,
) {
    // OpenCode 2.x nests the map under mcp.servers; older versions use mcp.
    // A server can itself be named "servers", so inspect the nested shape.
    let servers = servers.map(|value| {
        if provider == Provider::OpenCode {
            if let Some(nested) = value.get("servers").and_then(Value::as_object) {
                if nested.values().all(Value::is_object) {
                    return &value["servers"];
                }
            }
        }
        value
    });
    let Some(servers) = servers.and_then(Value::as_object) else {
        return;
    };
    for (name, config) in servers {
        if !config.is_object() {
            continue;
        }
        if provider == Provider::OpenCode
            && name == "timeout"
            && is_opencode_timeout_settings(config)
        {
            continue;
        }
        connections.push(McpConnection {
            provider,
            name: name.clone(),
            scope,
            config_path: path.to_string_lossy().into_owned(),
            transport: transport(config).into(),
            enabled: config.get("enabled").and_then(Value::as_bool) != Some(false)
                && config.get("disabled").and_then(Value::as_bool) != Some(true),
        });
    }
}

fn add_toml_file(
    connections: &mut Vec<McpConnection>,
    provider: Provider,
    scope: Scope,
    path: &Path,
) {
    let Some(raw) = std::fs::read_to_string(path).ok() else {
        return;
    };
    let Some(config) = toml::from_str::<toml::Value>(&raw).ok() else {
        return;
    };
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return;
    };
    for (name, entry) in servers {
        connections.push(McpConnection {
            provider,
            name: name.clone(),
            scope,
            config_path: path.to_string_lossy().into_owned(),
            transport: if entry.get("url").is_some() {
                "http"
            } else {
                "stdio"
            }
            .into(),
            enabled: entry.get("enabled").and_then(toml::Value::as_bool) != Some(false),
        });
    }
}

fn transport(config: &Value) -> &str {
    config
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            if config.get("url").is_some() {
                "http"
            } else {
                "stdio"
            }
        })
}

fn read_json(path: &Path) -> Option<Value> {
    crate::util::jsonc::parse(&std::fs::read_to_string(path).ok()?).ok()
}

/// Run `provider`'s CLI in `cwd` as the account it uses there.
fn run_cli(
    provider: Provider,
    accounts: &Accounts,
    args: Vec<String>,
    cwd: &str,
    timeout: Duration,
) -> Result<String, String> {
    let kind = provider.cli().ok_or("Unsupported MCP provider")?;
    let binary =
        crate::provider::resolve(kind).ok_or_else(|| format!("{provider} CLI not installed"))?;
    crate::cli::output_blocking_with(&binary, &args, &expand_home(cwd), timeout, |command| {
        accounts.apply(kind, command)
    })
}

fn opencode_major_version(cwd: &str) -> Result<u32, String> {
    let version = run_cli(
        Provider::OpenCode,
        &Accounts::default(),
        vec!["--version".into()],
        cwd,
        Duration::from_secs(10),
    )?;
    version
        .split_whitespace()
        .find_map(|part| {
            part.trim_start_matches('v')
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        })
        .filter(|major| matches!(major, 1 | 2))
        .ok_or_else(|| format!("Unsupported OpenCode version: {version}"))
}

fn add_args(
    provider: Provider,
    scope: Scope,
    name: &str,
    config: &serde_json::Value,
) -> Result<Vec<String>, String> {
    if provider == Provider::Claude {
        let config = serde_json::to_string(config).map_err(|e| e.to_string())?;
        return Ok(vec![
            "mcp".into(),
            "add-json".into(),
            name.into(),
            config,
            "--scope".into(),
            scope.id().into(),
        ]);
    }
    let object = config
        .as_object()
        .ok_or("Server configuration must be an object")?;
    let remote = object.get("url").and_then(serde_json::Value::as_str);
    let allowed: &[&str] = if remote.is_some() {
        &["type", "url", "bearerTokenEnvVar"]
    } else {
        &["type", "command", "args", "env"]
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!(
            "{provider} add cannot preserve '{key}'; edit its config file instead"
        ));
    }
    let kind = object.get("type").and_then(serde_json::Value::as_str);
    if remote.is_some() && !matches!(kind, None | Some("http") | Some("remote")) {
        return Err(format!("{provider} CLI supports HTTP URLs only"));
    }
    if remote.is_none() && !matches!(kind, None | Some("stdio") | Some("local")) {
        return Err("Local server type must be stdio".into());
    }
    let mut args = vec!["mcp".into(), "add".into(), name.into()];
    if let Some(url) = remote {
        let parsed = url::Url::parse(url).map_err(|_| "Invalid server URL")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("MCP URL must use HTTP or HTTPS".into());
        }
        args.extend(["--url".into(), url.into()]);
        if let Some(var) = object
            .get("bearerTokenEnvVar")
            .and_then(serde_json::Value::as_str)
        {
            args.extend(["--bearer-token-env-var".into(), var.into()]);
        }
    } else {
        args.extend(mcp_key_values(config, "env", "--env")?);
        let command = object
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("Local server needs a command")?;
        let parameters = object
            .get("args")
            .map(|value| value.as_array().ok_or("args must be an array"))
            .transpose()?;
        args.push("--".into());
        args.push(command.into());
        for parameter in parameters.into_iter().flatten() {
            args.push(
                parameter
                    .as_str()
                    .ok_or("args must contain strings")?
                    .into(),
            );
        }
    }
    Ok(args)
}

fn mcp_key_values(
    config: &serde_json::Value,
    field: &str,
    flag: &str,
) -> Result<Vec<String>, String> {
    let Some(value) = config.get(field) else {
        return Ok(Vec::new());
    };
    let values = value
        .as_object()
        .ok_or_else(|| format!("{field} must be an object"))?;
    let mut args = Vec::new();
    for (key, value) in values {
        let value = value
            .as_str()
            .ok_or_else(|| format!("{field} values must be strings"))?;
        args.extend([flag.to_owned(), format!("{key}={value}")]);
    }
    Ok(args)
}

/// Sign in to a remote server through `provider`'s CLI.
pub fn login(cwd: &str, accounts: &Accounts, provider: Provider, name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err("Invalid MCP server name".into());
    }
    let action = match provider {
        Provider::OpenCode => "auth",
        _ => "login",
    };
    run_cli(
        provider,
        accounts,
        vec!["mcp".into(), action.into(), name.into()],
        cwd,
        Duration::from_secs(180),
    )
    .map(drop)
}

pub fn remove(
    cwd: &str,
    accounts: &Accounts,
    provider: Provider,
    scope: Scope,
    name: &str,
) -> Result<(), String> {
    if !provider.can_remove() {
        return Err(format!(
            "Remove {name} in its {} config file",
            provider.label()
        ));
    }
    check_name(provider, name).map_err(|_| "Invalid MCP server name")?;
    run_cli(
        provider,
        accounts,
        vec![
            "mcp".into(),
            "remove".into(),
            name.into(),
            "--scope".into(),
            scope.id().into(),
        ],
        cwd,
        Duration::from_secs(30),
    )
    .map(drop)
}
/// One server's line in `claude mcp list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerHealth {
    pub name: String,
    /// "Connected", "Needs authentication", "Failed", "Disabled" or "Configured".
    pub status: &'static str,
    pub http: bool,
}

/// Claude Code's own check of each server it knows for `cwd`.
pub fn claude_health(cwd: &str, accounts: &Accounts) -> Result<Vec<ServerHealth>, String> {
    run_cli(
        Provider::Claude,
        accounts,
        vec!["mcp".into(), "list".into()],
        cwd,
        Duration::from_secs(30),
    )
    .map(|output| parse_health(&output))
}

fn parse_health(output: &str) -> Vec<ServerHealth> {
    output
        .lines()
        .filter_map(|line| {
            let (name, detail) = line.split_once(": ")?;
            let name = name.trim();
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return None;
            }
            let lower = detail.to_lowercase();
            let status = if lower.contains("connected") {
                "Connected"
            } else if lower.contains("authentication") || lower.contains("needs auth") {
                "Needs authentication"
            } else if lower.contains("failed") {
                "Failed"
            } else if lower.contains("disabled") {
                "Disabled"
            } else {
                "Configured"
            };
            Some(ServerHealth {
                name: name.into(),
                status,
                http: lower.contains("http"),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locations(home: &Path, project: &Path, desktop: &Path, opencode: &Path) -> Locations {
        Locations {
            home: home.into(),
            project: project.into(),
            claude_json: home.join(".claude.json"),
            codex_home: home.join(".codex"),
            desktop_config: desktop.into(),
            opencode_user_dir: opencode.into(),
            opencode_config: None,
        }
    }

    #[test]
    fn health_lines_become_statuses() {
        let output = "Checking MCP server health...\n\n\
            docs: npx docs-server - ✓ Connected\n\
            linear: https://mcp.linear.app/sse (HTTP) - ⚠ Needs authentication\n\
            broken: node broken.js - ✗ Failed to connect\n\
            My Server: npx other - ✓ Connected\n\
            quiet: npx quiet\n";
        let health = |name: &str, status, http| ServerHealth {
            name: name.into(),
            status,
            http,
        };
        assert_eq!(
            parse_health(output),
            [
                health("docs", "Connected", false),
                health("linear", "Needs authentication", true),
                health("broken", "Failed", false),
                health("quiet", "Configured", false),
            ]
        );
    }

    #[test]
    fn parses_single_server_from_standard_json() {
        let (name, server) = server_from_json(
            Provider::Claude,
            "",
            r#"{"mcpServers":{"docs":{"command":"npx","args":["server"]}}}"#,
        )
        .unwrap();
        assert_eq!(name, "docs");
        assert_eq!(server["command"], "npx");
        assert!(server_from_json(
            Provider::Claude,
            "",
            r#"{"mcpServers":{"one":{"command":"npx"},"two":{"command":"node"}}}"#
        )
        .is_err());
        assert!(server_from_json(
            Provider::Claude,
            "different",
            r#"{"mcpServers":{"docs":{"command":"npx"}}}"#
        )
        .is_err());
    }

    #[test]
    fn accepts_opencode_names_and_command_arrays() {
        let (name, server) = server_from_json(
            Provider::OpenCode,
            "docs server",
            r#"{"type":"local","command":["npx","-y","server"]}"#,
        )
        .unwrap();
        assert_eq!(name, "docs server");
        assert_eq!(server["command"], "npx");
        assert_eq!(server["args"], serde_json::json!(["-y", "server"]));
        assert!(server_from_json(Provider::Claude, "docs server", r#"{"command":"npx"}"#).is_err());
        assert!(server_from_json(Provider::OpenCode, "docs", r#"{"command":[]}"#).is_err());
    }

    #[test]
    fn writes_opencode_one_config_with_environment() {
        let root =
            std::env::temp_dir().join(format!("monocode-opencode-one-{}", rand::random::<u128>()));
        let path = root.join("opencode.jsonc");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, "{\n // keep this setting\n \"theme\": \"dark\", \"mcp\": {\"existing\": {\"type\": \"remote\", \"url\": \"https://example.com\"},},\n}").unwrap();
        let (_, server) = server_from_json(
            Provider::OpenCode,
            "docs",
            r#"{"type":"local","command":["npx","-y","docs"],"environment":{"TOKEN":"{env:DOCS_TOKEN}"},"enabled":true}"#,
        ).unwrap();
        write_opencode_server(&path, "docs", server, 1).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("// keep this setting"));
        let config = crate::util::jsonc::parse(&raw).unwrap();
        assert_eq!(config["theme"], "dark");
        assert_eq!(config["mcp"]["existing"]["url"], "https://example.com");
        assert_eq!(
            config["mcp"]["docs"]["command"],
            serde_json::json!(["npx", "-y", "docs"])
        );
        assert_eq!(
            config["mcp"]["docs"]["environment"]["TOKEN"],
            "{env:DOCS_TOKEN}"
        );
        assert_eq!(config["mcp"]["docs"]["enabled"], true);
        assert!(
            write_opencode_server(&path, "docs", serde_json::json!({"command":"npx"}), 1).is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn writes_opencode_two_config_and_normalizes_standard_env() {
        let root =
            std::env::temp_dir().join(format!("monocode-opencode-two-{}", rand::random::<u128>()));
        let path = root.join("opencode.json");
        let (_, server) = server_from_json(
            Provider::OpenCode,
            "docs",
            r#"{"mcpServers":{"docs":{"command":"npx","args":["docs"],"env":{"TOKEN":"{env:DOCS_TOKEN}"},"enabled":false}}}"#,
        ).unwrap();
        write_opencode_server(&path, "docs", server, 2).unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcp"]["servers"]["docs"]["command"],
            serde_json::json!(["npx", "docs"])
        );
        assert_eq!(
            config["mcp"]["servers"]["docs"]["environment"]["TOKEN"],
            "{env:DOCS_TOKEN}"
        );
        assert_eq!(config["mcp"]["servers"]["docs"]["disabled"], true);
        assert!(config["mcp"]["docs"].is_null());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adds_opencode_two_server_without_changing_existing_timeouts_or_servers() {
        let root = std::env::temp_dir().join(format!(
            "monocode-opencode-timeout-{}",
            rand::random::<u128>()
        ));
        let path = root.join("opencode.json");
        std::fs::create_dir_all(&root).unwrap();
        let original = serde_json::json!({
            "mcp": {
                "timeout": {"startup": 45000, "catalog": 30000, "execution": 600000},
                "servers": {
                    "existing": {"type": "local", "command": ["node", "server.js"]}
                }
            }
        });
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();

        let result = write_opencode_server(
            &path,
            "docs",
            serde_json::json!({"url": "https://example.com/mcp"}),
            2,
        );
        let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        std::fs::remove_dir_all(root).unwrap();

        result.unwrap();
        assert_eq!(config["mcp"]["timeout"], original["mcp"]["timeout"]);
        assert_eq!(
            config["mcp"]["servers"]["existing"],
            original["mcp"]["servers"]["existing"]
        );
        assert_eq!(
            config["mcp"]["servers"]["docs"],
            serde_json::json!({"type": "remote", "url": "https://example.com/mcp"})
        );
    }

    #[test]
    fn rejects_legacy_server_named_timeout_without_changing_config() {
        for server in [
            serde_json::json!({"type": "remote", "url": "https://old.example/mcp"}),
            serde_json::json!({"type": "local", "command": ["node", "server.js"]}),
        ] {
            let root = std::env::temp_dir().join(format!(
                "monocode-opencode-legacy-timeout-{}",
                rand::random::<u128>()
            ));
            let path = root.join("opencode.json");
            std::fs::create_dir_all(&root).unwrap();
            let original = serde_json::to_vec(&serde_json::json!({
                "mcp": {"timeout": server}
            }))
            .unwrap();
            std::fs::write(&path, &original).unwrap();

            let result = write_opencode_server(
                &path,
                "timeout",
                serde_json::json!({"url": "https://new.example/mcp"}),
                2,
            );
            let contents = std::fs::read(&path).unwrap();
            std::fs::remove_dir_all(root).unwrap();

            assert_eq!(
                result,
                Err("Existing OpenCode config uses the 1.x MCP layout".into())
            );
            assert_eq!(contents, original);
        }
    }

    #[test]
    fn adds_opencode_two_server_with_timeouts_and_no_existing_servers_map() {
        for timeout in [
            serde_json::json!({"startup": 45000, "catalog": 30000, "execution": 600000}),
            serde_json::json!({"catalog": 30000.0}),
            serde_json::json!({}),
        ] {
            let root = std::env::temp_dir().join(format!(
                "monocode-opencode-timeout-only-{}",
                rand::random::<u128>()
            ));
            let path = root.join("opencode.json");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({"mcp": {"timeout": timeout}})).unwrap(),
            )
            .unwrap();

            let result = write_opencode_server(
                &path,
                "docs",
                serde_json::json!({"url": "https://example.com/mcp"}),
                2,
            );
            let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            std::fs::remove_dir_all(root).unwrap();

            result.unwrap();
            assert_eq!(config["mcp"]["timeout"], timeout);
            assert_eq!(
                config["mcp"]["servers"]["docs"],
                serde_json::json!({"type": "remote", "url": "https://example.com/mcp"})
            );
        }
    }

    #[test]
    fn chooses_existing_opencode_jsonc_and_custom_user_config() {
        let root =
            std::env::temp_dir().join(format!("monocode-opencode-path-{}", rand::random::<u128>()));
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("opencode.jsonc"), "{}").unwrap();
        assert_eq!(
            opencode_config_path(&home, &project, Scope::Project, None),
            project.join("opencode.jsonc")
        );
        std::fs::remove_file(project.join("opencode.jsonc")).unwrap();
        std::fs::create_dir_all(project.join(".opencode")).unwrap();
        std::fs::write(project.join(".opencode/opencode.jsonc"), "{}").unwrap();
        assert_eq!(
            opencode_config_path(&home, &project, Scope::Project, None),
            project.join(".opencode/opencode.jsonc")
        );
        let custom = root.join("custom.jsonc");
        assert_eq!(
            opencode_config_path(&home, &project, Scope::User, Some(&custom)),
            custom
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opencode_user_servers_live_in_the_xdg_config_folder() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let xdg = root.path().join("cfg/opencode");
        let project = root.path().join("project");
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        let server =
            |name: &str| format!(r#"{{"mcp":{{"{name}":{{"type":"local","command":["node"]}}}}}}"#);
        std::fs::write(xdg.join("opencode.json"), server("xdg")).unwrap();
        std::fs::write(
            home.join(".config/opencode/opencode.json"),
            server("unread"),
        )
        .unwrap();
        let found = discover_in(&locations(
            &home,
            &project,
            &root.path().join("desktop.json"),
            &xdg,
        ));
        let names: Vec<_> = found.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["xdg"]);
        assert_eq!(
            opencode_config_path(&xdg, &project, Scope::User, None),
            xdg.join("opencode.json")
        );
    }

    #[test]
    fn concurrent_additions_keep_every_server() {
        let root =
            std::env::temp_dir().join(format!("monocode-mcp-lock-{}", rand::random::<u128>()));
        let path = root.join(".cursor/mcp.json");
        std::thread::scope(|scope| {
            for index in 0..8 {
                let path = path.clone();
                scope.spawn(move || {
                    write_json_server(
                        &path,
                        &format!("server-{index}"),
                        serde_json::json!({"command":"npx"}),
                    )
                    .unwrap();
                });
            }
        });
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"].as_object().unwrap().len(), 8);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replacing_config_restricts_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("monocode-mcp-mode-{}", rand::random::<u128>()));
        let path = root.join("mcp.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, r#"{"mcpServers":{}}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_json_server(&path, "new", serde_json::json!({"command":"npx"})).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn writes_server_without_discarding_other_configuration() {
        let root =
            std::env::temp_dir().join(format!("monocode-mcp-write-{}", rand::random::<u128>()));
        let path = root.join(".cursor/mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"otherSetting":true,"mcpServers":{"existing":{"command":"node"}}}"#,
        )
        .unwrap();
        write_json_server(&path, "new", serde_json::json!({"command":"npx"})).unwrap();
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["otherSetting"], true);
        assert_eq!(value["mcpServers"]["existing"]["command"], "node");
        assert_eq!(value["mcpServers"]["new"]["command"], "npx");
        assert!(write_json_server(&path, "new", serde_json::json!({"command":"npx"})).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adds_to_existing_cursor_jsonc() {
        let root =
            std::env::temp_dir().join(format!("monocode-mcp-jsonc-{}", rand::random::<u128>()));
        let path = root.join(".cursor/mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\n // existing server\n \"mcpServers\": {\"old\": {\"command\": \"node\",},},\n}",
        )
        .unwrap();
        write_json_server(&path, "new", serde_json::json!({"command":"npx"})).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("// existing server"));
        let value = crate::util::jsonc::parse(&raw).unwrap();
        assert_eq!(value["mcpServers"]["old"]["command"], "node");
        assert_eq!(value["mcpServers"]["new"]["command"], "npx");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn adding_through_a_symlink_changes_the_linked_file() {
        let root = tempfile::tempdir().unwrap();
        let dotfiles = root.path().join("dotfiles/mcp.json");
        std::fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
        std::fs::write(&dotfiles, "{\n  // shared\n  \"mcpServers\": {}\n}\n").unwrap();
        let link = root.path().join(".cursor/mcp.json");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dotfiles, &link).unwrap();

        write_json_server(&link, "new", serde_json::json!({"command":"npx"})).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_dir(dotfiles.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        let raw = std::fs::read_to_string(&dotfiles).unwrap();
        assert!(raw.contains("// shared"));
        assert_eq!(
            crate::util::jsonc::parse(&raw).unwrap()["mcpServers"]["new"]["command"],
            "npx"
        );
    }

    #[test]
    fn rewriting_plain_json_keeps_the_key_order() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mcp.json");
        std::fs::write(
            &path,
            r#"{"zeta":1,"mcpServers":{"old":{"command":"node"}},"alpha":2}"#,
        )
        .unwrap();
        write_json_server(&path, "new", serde_json::json!({"command":"npx"})).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let at = |key: &str| raw.find(&format!("\"{key}\"")).unwrap();
        assert!(at("zeta") < at("mcpServers") && at("mcpServers") < at("alpha"));
        assert!(at("old") < at("new"));
    }

    #[test]
    fn a_selected_claude_account_supplies_its_config_and_cli_environment() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let accounts = Accounts {
            claude: Profile::new("work", root.path()),
            ..Default::default()
        };
        let profile = root.path().join("provider-accounts/claude/work");
        assert_eq!(
            accounts.claude_json(&home, None).unwrap(),
            profile.join(".claude.json")
        );
        assert_eq!(
            Accounts::default()
                .claude_json(&home, Some(root.path().join("cfg")))
                .unwrap(),
            root.path().join("cfg/.claude.json")
        );
        assert_eq!(
            Accounts::default().claude_json(&home, None).unwrap(),
            home.join(".claude.json")
        );

        let mut command = std::process::Command::new("claude");
        accounts.apply(Kind::Claude, &mut command).unwrap();
        let config_dir = command
            .get_envs()
            .find(|(key, _)| *key == "CLAUDE_CONFIG_DIR")
            .and_then(|(_, value)| value);
        assert_eq!(config_dir, Some(profile.as_os_str()));
    }

    #[cfg(unix)]
    #[test]
    fn claude_local_servers_are_found_under_the_resolved_project_path() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let real = root.path().join("real/app");
        std::fs::create_dir_all(real.join(".git")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path().join("real"), &link).unwrap();
        let mut projects = serde_json::Map::new();
        projects.insert(
            real.canonicalize().unwrap().to_string_lossy().into_owned(),
            serde_json::json!({"mcpServers": {"local": {"command": "npx"}}}),
        );
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({ "projects": projects }).to_string(),
        )
        .unwrap();
        let found = discover_in(&locations(
            &home,
            &link.join("app"),
            &root.path().join("desktop.json"),
            &root.path().join("opencode"),
        ));
        let names: Vec<_> = found
            .iter()
            .map(|server| (server.name.as_str(), server.scope))
            .collect();
        assert_eq!(names, [("local", Scope::Local)]);
    }

    #[test]
    fn capabilities_and_scopes_come_from_the_provider() {
        assert_eq!(Provider::ClaudeDesktop.kind(), Kind::Claude);
        assert_eq!(Provider::ClaudeDesktop.label(), "Claude Desktop");
        assert!(!Provider::ClaudeDesktop.can_sign_in("http"));
        assert!(Provider::Cursor.can_sign_in("http"));
        assert!(!Provider::Codex.can_sign_in("stdio"));
        assert!(Provider::Claude.can_remove() && !Provider::Codex.can_remove());
        assert_eq!(Provider::Codex.scopes(), [Scope::User]);
        assert_eq!(
            Provider::parse("claude_desktop"),
            Some(Provider::ClaudeDesktop)
        );
        assert_eq!(Provider::parse("grok"), None);
        assert!(remove(
            "/",
            &Accounts::default(),
            Provider::Cursor,
            Scope::User,
            "docs"
        )
        .is_err());
    }

    #[test]
    fn discovers_provider_configs_without_exposing_credentials() {
        let root = std::env::temp_dir().join(format!("monocode-mcp-{}", rand::random::<u128>()));
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        // Stop the ancestor walk inside the fixture so real user configs (which
        // live in ancestors of the temp dir on a dev machine) are never read.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(home.join(".claude.json"), r#"{"mcpServers":{"one":{"type":"http","url":"https://example.com","headers":{"Authorization":"secret"}}}}"#).unwrap();
        std::fs::write(
            home.join(".cursor/mcp.json"),
            r#"{"mcpServers":{"two":{"command":"npx"}}}"#,
        )
        .unwrap();
        let desktop = root.join("claude_desktop_config.json");
        std::fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        std::fs::write(&desktop, r#"{"mcpServers":{"desktop":{"command":"npx"}}}"#).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            "[mcp_servers.three]\nurl = 'https://example.com'\n",
        )
        .unwrap();
        let codex_raw = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        let codex_config: toml::Value = toml::from_str(&codex_raw).unwrap();
        assert!(codex_config.get("mcp_servers").is_some());
        std::fs::write(home.join(".config/opencode/opencode.jsonc"), "{\"mcp\": {\"servers\": {\"four\": {\"type\": \"remote\", \"url\": \"https://example.com\",},},}}").unwrap();
        let found = discover_in(&locations(
            &home,
            &project,
            &desktop,
            &home.join(".config/opencode"),
        ));
        let names: Vec<_> = found
            .iter()
            .map(|entry| (entry.provider.id(), entry.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("claude", "one"),
                ("claude_desktop", "desktop"),
                ("codex", "three"),
                ("cursor", "two"),
                ("opencode", "four")
            ]
        );
        assert!(!serde_json::to_string(&found).unwrap().contains("secret"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovery_preserves_disabled_servers_across_opencode_versions() {
        for servers in [
            serde_json::json!({
                "off": {"type":"local", "command":["node"], "enabled":false},
                "on": {"type":"local", "command":["node"]}
            }),
            serde_json::json!({"servers": {
                "off": {"type":"local", "command":["node"], "disabled":true},
                "on": {"type":"local", "command":["node"], "disabled":false}
            }}),
        ] {
            let mut found = Vec::new();
            add_json_servers(
                &mut found,
                Provider::OpenCode,
                Scope::Project,
                Path::new("opencode.json"),
                Some(&servers),
            );
            assert_eq!(found.len(), 2);
            assert!(
                !found
                    .iter()
                    .find(|server| server.name == "off")
                    .unwrap()
                    .enabled
            );
            assert!(
                found
                    .iter()
                    .find(|server| server.name == "on")
                    .unwrap()
                    .enabled
            );
        }
    }

    #[test]
    fn discovery_does_not_treat_opencode_timeouts_as_servers() {
        for timeouts in [
            serde_json::json!({}),
            serde_json::json!({"startup":45000}),
            serde_json::json!({"startup":45000,"catalog":60000,"execution":60000}),
        ] {
            let mut found = Vec::new();
            add_json_servers(
                &mut found,
                Provider::OpenCode,
                Scope::Project,
                Path::new("opencode.json"),
                Some(&serde_json::json!({"timeout":timeouts})),
            );
            assert!(found.is_empty());
        }
        let mut found = Vec::new();
        add_json_servers(
            &mut found,
            Provider::OpenCode,
            Scope::Project,
            Path::new("opencode.json"),
            Some(&serde_json::json!({"timeout":{"type":"local","command":["node"]}})),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "timeout");
    }

    #[test]
    fn discovery_preserves_codex_enablement() {
        let root =
            std::env::temp_dir().join(format!("monocode-mcp-enabled-{}", rand::random::<u128>()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.off]\ncommand = 'node'\nenabled = false\n[mcp_servers.on]\ncommand = 'node'\n",
        ).unwrap();
        let mut found = Vec::new();
        add_toml_file(&mut found, Provider::Codex, Scope::User, &path);
        assert_eq!(found.len(), 2);
        assert!(
            !found
                .iter()
                .find(|server| server.name == "off")
                .unwrap()
                .enabled
        );
        assert!(
            found
                .iter()
                .find(|server| server.name == "on")
                .unwrap()
                .enabled
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn does_not_duplicate_home_configs_or_hide_a_server_named_servers() {
        let root = std::env::temp_dir().join(format!("monocode-mcp-{}", rand::random::<u128>()));
        let project = root.join("work/notes");
        std::fs::create_dir_all(root.join(".cursor")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            root.join(".cursor/mcp.json"),
            r#"{"mcpServers":{"servers":{"command":"npx"},"docs":{"command":"node"}}}"#,
        )
        .unwrap();
        let found = discover_in(&locations(
            &root,
            &project,
            &root.join("desktop.json"),
            &root.join(".config/opencode"),
        ));
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|server| server.scope == Scope::User));
        assert!(found.iter().any(|server| server.name == "servers"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
