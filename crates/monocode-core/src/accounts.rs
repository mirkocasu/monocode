//! Provider-owned sign-ins. Metadata never contains credentials.
pub(crate) mod claude_json;
#[cfg(target_os = "macos")]
pub(crate) mod claude_keychain;
mod desktop;
mod identity;
pub(crate) use desktop::DesktopOverrides;
pub(crate) mod login;
mod transfer;
pub use identity::Identity;
pub use login::arguments as login_arguments;
pub use login::{authenticate, AuthAction};
mod processes;
#[cfg(test)]
mod tests;
pub use processes::stop_processes;
pub(crate) use processes::{track, Tracked};

use crate::provider::Kind;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
};

pub const DEFAULT: &str = "default";
static CLAUDE_ENTRYPOINT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Opt-in: label spawned Claude processes as Monocode instead of the default
/// `sdk-cli`, which is metered at a higher subscription rate
/// (anthropics/claude-code#97074).
pub fn set_claude_entrypoint(on: bool) {
    CLAUDE_ENTRYPOINT.store(on, std::sync::atomic::Ordering::Relaxed);
}
pub fn claude_entrypoint() -> bool {
    CLAUDE_ENTRYPOINT.load(std::sync::atomic::Ordering::Relaxed)
}
/// The providers whose accounts are managed, in display order.
pub fn providers() -> impl Iterator<Item = Kind> {
    Kind::ALL.into_iter().filter(|kind| kind.facts().accounts)
}
fn default_id() -> String {
    DEFAULT.into()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    /// Supplied by the native store, never accepted from persisted settings.
    #[serde(skip)]
    pub root: Option<PathBuf>,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            id: default_id(),
            root: None,
        }
    }
}
impl Profile {
    pub fn new(id: &str, root: &Path) -> Self {
        Self::at(id, Some(root))
    }
    pub fn at(id: &str, root: Option<&Path>) -> Self {
        let mut profile = Self {
            id: id.into(),
            root: None,
        };
        profile.attach_root(root);
        profile
    }
    pub fn attach_root(&mut self, root: Option<&Path>) {
        if self.id == DEFAULT {
            self.root = None;
        } else if self.root.is_none() {
            self.root = root.map(Path::to_path_buf);
        }
    }
    pub fn directory(&self, kind: Kind) -> Result<Option<PathBuf>, String> {
        if self.id == DEFAULT {
            return Ok(None);
        }
        if !supports_profiles(kind) {
            return Err("Provider account profiles are not supported for this provider".into());
        }
        validate_id(&self.id)?;
        let root = self
            .root
            .as_ref()
            .ok_or("Provider account storage is unavailable")?;
        Ok(Some(
            root.join("provider-accounts")
                .join(kind.id())
                .join(&self.id),
        ))
    }
    pub(crate) fn claude_config_dir(&self) -> Result<Option<PathBuf>, String> {
        self.directory(Kind::Claude)
    }
    pub(crate) fn claude_json(&self) -> Result<PathBuf, String> {
        self.claude_json_with(crate::util::env::home)
    }
    fn claude_json_with(&self, home: impl FnOnce() -> Option<PathBuf>) -> Result<PathBuf, String> {
        let dir = self
            .claude_config_dir()?
            .or_else(home)
            .ok_or("Could not find the Claude Code home directory")?;
        Ok(dir.join(".claude.json"))
    }
    pub fn home(&self, kind: Kind) -> Result<PathBuf, String> {
        self.home_with(kind, |var| std::env::var_os(var), crate::util::env::home)
    }
    fn home_with(
        &self,
        kind: Kind,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
        home: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<PathBuf, String> {
        if let Some(dir) = self.directory(kind)? {
            return Ok(dir);
        }
        match kind {
            Kind::Codex => env_dir_with("CODEX_HOME", env)
                .or_else(|| home().map(|p| p.join(".codex")))
                .ok_or_else(|| format!("Could not find the {} home directory", kind.label())),
            // The default Claude account always means Claude's own default
            // profile (~/.claude), never an inherited CLAUDE_CONFIG_DIR.
            Kind::Claude => home()
                .map(|p| p.join(".claude"))
                .ok_or_else(|| format!("Could not find the {} home directory", kind.label())),
            _ => Err(format!("{} has no account home folder", kind.label())),
        }
    }
    pub fn apply(&self, kind: Kind, command: &mut Command) -> Result<(), String> {
        self.apply_with_resume(kind, command, None)
    }
    pub(crate) fn apply_with_resume(
        &self,
        kind: Kind,
        command: &mut Command,
        resume_session_id: Option<&str>,
    ) -> Result<(), String> {
        self.apply_labelled(kind, command, claude_entrypoint(), resume_session_id)
    }
    fn apply_labelled(
        &self,
        kind: Kind,
        command: &mut Command,
        label_entrypoint: bool,
        resume_session_id: Option<&str>,
    ) -> Result<(), String> {
        if kind == Kind::Claude {
            // MonoCode may be launched from inside a Claude Code session, and
            // inherited markers cause a spawned Claude CLI to refuse nested
            // startup before reading stdin.
            command
                .env_remove("CLAUDECODE")
                .env_remove("CLAUDE_CODE_SSE_PORT");
            if label_entrypoint {
                command.env("CLAUDE_CODE_ENTRYPOINT", "monocode");
            } else {
                command.env_remove("CLAUDE_CODE_ENTRYPOINT");
            }
        }
        let Some(dir) = self.directory(kind)? else {
            if kind == Kind::Claude {
                apply_default_claude_profile(command, resume_session_id);
            }
            return Ok(());
        };
        // The account's folder replaces the CLI's own, and credentials in the
        // environment would sign it in as someone else.
        let credentials: &[&str] = match kind {
            Kind::Claude => &[
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
            ],
            Kind::Codex => &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"],
            _ => {
                return Err("Provider account profiles are not supported for this provider".into())
            }
        };
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Could not create the account directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        match kind {
            Kind::Claude => {
                if let Some(home) = crate::util::env::home() {
                    sync_global_skills(&dir, &home.join(".claude/skills"));
                }
                command.env("CLAUDE_CONFIG_DIR", &dir).env(
                    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
                    claude_credential_selector(Some(&dir)),
                );
            }
            Kind::Codex => {
                if let Some(global) = default_codex_skills_dir() {
                    sync_global_skills(&dir, &global);
                }
                command.env("CODEX_HOME", &dir);
            }
            _ => {}
        }
        for var in credentials {
            command.env_remove(var);
        }
        Ok(())
    }
    pub fn identity(&self, kind: Kind) -> Option<Identity> {
        identity::read(self, kind)
    }
    pub fn transfer(&self, to: &Self, kind: Kind, thread: &str) -> Result<(), String> {
        transfer::transfer(self, to, kind, thread)
    }
    pub fn remove_credentials(&self, kind: Kind) -> Result<(), String> {
        let dir = self
            .directory(kind)?
            .ok_or("The default provider account cannot be removed")?;
        #[cfg(target_os = "macos")]
        if kind == Kind::Claude {
            claude_keychain::delete(&dir)?;
        }
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
            }
            Ok(_) => std::fs::remove_file(dir).map_err(|e| e.to_string()),
        }
    }
}

fn env_dir_with(var: &str, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn default_codex_skills_dir() -> Option<PathBuf> {
    env_dir_with("CODEX_HOME", |var| std::env::var_os(var))
        .or_else(|| crate::util::env::home().map(|home| home.join(".codex")))
        .map(|dir| dir.join("skills"))
}

/// Expose global skills (`~/.claude/skills` or `~/.codex/skills`) inside an
/// isolated secondary provider account folder via per-entry symlinks so the
/// spawned CLI discovers global skills without sharing credentials or
/// clobbering account-specific skills or Codex's `.system` directory.
#[cfg(unix)]
fn sync_global_skills(account_dir: &Path, global_skills: &Path) {
    if !global_skills.is_dir() {
        return;
    }
    let target_dir = account_dir.join("skills");
    if let (Ok(global_canon), Ok(target_canon)) = (
        std::fs::canonicalize(global_skills),
        std::fs::canonicalize(&target_dir),
    ) {
        if global_canon == target_canon {
            return;
        }
    }
    match std::fs::symlink_metadata(&target_dir) {
        Ok(meta) if meta.file_type().is_symlink() => return,
        Ok(meta) if !meta.is_dir() => return,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::create_dir_all(&target_dir).is_err() {
                return;
            }
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o700));
        }
        Err(_) => return,
    }
    // Remove stale symlinks that used to point into `global_skills`.
    if let Ok(entries) = std::fs::read_dir(&target_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_symlink() {
                continue;
            }
            let Ok(target) = std::fs::read_link(&path) else {
                continue;
            };
            if target.starts_with(global_skills) && !target.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let Ok(entries) = std::fs::read_dir(global_skills) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        // Skip dotfiles (`.DS_Store`) and Codex's managed `.system` directory.
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let dest = target_dir.join(&name);
        if matches!(
            std::fs::symlink_metadata(&dest),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        ) {
            let _ = std::os::unix::fs::symlink(entry.path(), &dest);
        }
    }
}

#[cfg(not(unix))]
fn sync_global_skills(_account_dir: &Path, _global_skills: &Path) {}

/// The `CLAUDE_SECURESTORAGE_CONFIG_DIR` value a Claude profile launches with,
/// and the selector usage reads its credentials by. Claude treats an empty
/// value as its default, unsuffixed Keychain store even when
/// `CLAUDE_CONFIG_DIR` is set.
pub(crate) fn claude_credential_selector(config_dir: Option<&Path>) -> &std::ffi::OsStr {
    config_dir.map_or(std::ffi::OsStr::new(""), Path::as_os_str)
}

/// The default account is Claude's own default profile. A selector inherited
/// from a launching terminal must not move its sign-in or turns away from the
/// default credential store that usage reads.
fn apply_default_claude_profile(command: &mut Command, resume_session_id: Option<&str>) {
    command.env(
        "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        claude_credential_selector(None),
    );
    match legacy_claude_config_dir(resume_session_id) {
        Some(dir) => {
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        None => {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
    }
}

/// Earlier builds passed an inherited `CLAUDE_CONFIG_DIR` through to the
/// default account, so a conversation whose transcript only exists there keeps
/// running under that directory instead of the default one.
pub(crate) fn legacy_claude_config_dir(provider_session_id: Option<&str>) -> Option<PathBuf> {
    let inherited = env_dir_with("CLAUDE_CONFIG_DIR", |var| std::env::var_os(var))?;
    let default = crate::util::env::home()?.join(".claude");
    legacy_transcript_dir(provider_session_id?, &default, inherited)
}

fn legacy_transcript_dir(session_id: &str, default: &Path, inherited: PathBuf) -> Option<PathBuf> {
    (find_claude_transcript(default, session_id).is_none()
        && find_claude_transcript(&inherited, session_id).is_some())
    .then_some(inherited)
}

fn is_claude_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Claude keeps each conversation at `projects/<project>/<session id>.jsonl`
/// under its config directory.
fn find_claude_transcript(config_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_claude_session_id(session_id) {
        return None;
    }
    let transcript_name = format!("{session_id}.jsonl");
    std::fs::read_dir(config_dir.join("projects"))
        .ok()?
        .flatten()
        .find_map(|project| {
            let candidate = project.path().join(&transcript_name);
            candidate.is_file().then_some(candidate)
        })
}

pub fn supports_profiles(kind: Kind) -> bool {
    kind.facts().profiles
}
pub fn supports_accounts(kind: Kind) -> bool {
    kind.facts().accounts
}
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Err("Invalid provider account id".into())
    } else {
        Ok(())
    }
}
fn clean_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(48)
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Account {
    pub id: String,
    pub provider: String,
    pub label: String,
}
impl Account {
    pub fn is_default(&self) -> bool {
        self.id == DEFAULT
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    pub accounts: Vec<Account>,
    pub selections: HashMap<String, HashMap<String, String>>,
}
impl Book {
    pub fn list(&self, kind: Kind) -> Vec<Account> {
        if !supports_accounts(kind) {
            return Vec::new();
        }
        let label = self
            .accounts
            .iter()
            .find(|a| a.provider == kind.id() && a.is_default())
            .map(|a| clean_label(&a.label))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Default account".into());
        let mut rows = vec![Account {
            id: DEFAULT.into(),
            provider: kind.id().into(),
            label,
        }];
        if supports_profiles(kind) {
            for a in self
                .accounts
                .iter()
                .filter(|a| a.provider == kind.id() && !a.is_default())
            {
                let label = clean_label(&a.label);
                if validate_id(&a.id).is_ok()
                    && !label.is_empty()
                    && !rows.iter().any(|row| row.id == a.id)
                {
                    rows.push(Account { label, ..a.clone() });
                }
            }
        }
        rows
    }
    pub fn add(&mut self, kind: Kind, label: &str) -> Result<Account, String> {
        if !supports_profiles(kind) {
            return Err("This provider supports only its default account".into());
        }
        let label = clean_label(label);
        let account = Account {
            id: format!("account-{}", uuid::Uuid::new_v4()),
            provider: kind.id().into(),
            label: if label.is_empty() {
                format!("Account {}", self.list(kind).len() + 1)
            } else {
                label
            },
        };
        self.accounts.push(account.clone());
        Ok(account)
    }
    pub fn rename(&mut self, kind: Kind, id: &str, label: &str) -> Result<(), String> {
        let label = clean_label(label);
        if label.is_empty() || !self.exists(kind, id) {
            return Err("Account name is empty or account no longer exists".into());
        }
        if let Some(account) = self
            .accounts
            .iter_mut()
            .find(|a| a.provider == kind.id() && a.id == id)
        {
            account.label = label;
        } else {
            self.accounts.push(Account {
                id: id.into(),
                provider: kind.id().into(),
                label,
            });
        }
        Ok(())
    }
    pub fn exists(&self, kind: Kind, id: &str) -> bool {
        if !supports_accounts(kind) {
            return false;
        }
        if id == DEFAULT {
            return true;
        }
        supports_profiles(kind)
            && validate_id(id).is_ok()
            && self.accounts.iter().any(|a| {
                a.provider == kind.id() && a.id == id && a.label.split_whitespace().next().is_some()
            })
    }
    pub fn account_label(&self, kind: Kind, id: &str) -> Option<String> {
        if !supports_accounts(kind) {
            return None;
        }
        if id == DEFAULT {
            return Some(
                self.accounts
                    .iter()
                    .find(|a| a.provider == kind.id() && a.is_default())
                    .map(|a| clean_label(&a.label))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Default account".into()),
            );
        }
        if !supports_profiles(kind) || validate_id(id).is_err() {
            return None;
        }
        self.accounts
            .iter()
            .find(|a| a.provider == kind.id() && a.id == id)
            .map(|a| clean_label(&a.label))
            .filter(|s| !s.is_empty())
    }
    pub fn remove(&mut self, kind: Kind, id: &str) -> Result<(), String> {
        if id == DEFAULT || !self.exists(kind, id) {
            return Err("This account cannot be removed".into());
        }
        self.accounts
            .retain(|a| a.provider != kind.id() || a.id != id);
        for selections in self.selections.values_mut() {
            if selections.get(kind.id()).is_some_and(|v| v == id) {
                selections.remove(kind.id());
            }
        }
        Ok(())
    }
    pub fn selected(&self, kind: Kind, project: &str) -> String {
        self.selections
            .get(&project_key(project))
            .and_then(|s| s.get(kind.id()))
            .filter(|id| self.exists(kind, id))
            .cloned()
            .unwrap_or_else(default_id)
    }
    pub fn select(&mut self, kind: Kind, project: &str, id: &str) -> Result<(), String> {
        if !self.exists(kind, id) {
            return Err("Provider account no longer exists".into());
        }
        self.selections
            .entry(project_key(project))
            .or_default()
            .insert(kind.id().into(), id.into());
        Ok(())
    }
}
/// The key the desktop app stores a project's selection under: an empty project selects for `~`.
fn project_key(project: &str) -> String {
    let project = project.trim();
    crate::util::paths::path_key(if project.is_empty() { "~" } else { project })
}

#[cfg(all(test, unix))]
mod global_skills_tests {
    use super::*;

    #[test]
    fn secondary_account_symlinks_global_skills_without_clobbering_local_or_deleting_originals() {
        let temp = tempfile::tempdir().unwrap();
        let global_skills = temp.path().join("global-claude/skills");
        let account_root = temp.path().join("data");
        let profile = Profile {
            id: "work".into(),
            root: Some(account_root.clone()),
        };
        let account_dir = profile.directory(Kind::Claude).unwrap().unwrap();
        std::fs::create_dir_all(&account_dir).unwrap();

        // Global skills + hidden .system entry that must be skipped.
        std::fs::create_dir_all(global_skills.join("deploy")).unwrap();
        std::fs::write(global_skills.join("deploy/SKILL.md"), "global deploy").unwrap();
        std::fs::create_dir_all(global_skills.join("shared")).unwrap();
        std::fs::write(global_skills.join("shared/SKILL.md"), "global shared").unwrap();
        std::fs::create_dir_all(global_skills.join(".system")).unwrap();
        std::fs::write(global_skills.join(".system/SKILL.md"), "system").unwrap();

        // Account-local skill with the same name as `shared` must stay untouched.
        std::fs::create_dir_all(account_dir.join("skills/shared")).unwrap();
        std::fs::write(account_dir.join("skills/shared/SKILL.md"), "account local").unwrap();

        sync_global_skills(&account_dir, &global_skills);

        assert_eq!(
            std::fs::read_to_string(account_dir.join("skills/deploy/SKILL.md")).unwrap(),
            "global deploy"
        );
        assert_eq!(
            std::fs::read_to_string(account_dir.join("skills/shared/SKILL.md")).unwrap(),
            "account local",
            "account-local skill must not be overwritten"
        );
        assert!(
            !account_dir.join("skills/.system").exists(),
            "hidden/system directories must not be linked"
        );

        // Removing a global skill cleans up its stale symlink on next sync.
        std::fs::remove_dir_all(global_skills.join("deploy")).unwrap();
        sync_global_skills(&account_dir, &global_skills);
        assert!(std::fs::symlink_metadata(account_dir.join("skills/deploy")).is_err());

        // Re-link another global skill and ensure deleting the account directory
        // leaves the global skill files intact.
        std::fs::create_dir_all(global_skills.join("lint")).unwrap();
        std::fs::write(global_skills.join("lint/SKILL.md"), "global lint").unwrap();
        sync_global_skills(&account_dir, &global_skills);
        assert!(account_dir.join("skills/lint/SKILL.md").exists());
        std::fs::remove_dir_all(&account_dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(global_skills.join("lint/SKILL.md")).unwrap(),
            "global lint"
        );
    }
}
