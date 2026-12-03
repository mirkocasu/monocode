//! Persisted automations, scheduling, event deduplication, and run history.
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::inbox::Provider;
use crate::schedule::{self, ScheduleKind};
use crate::util::ids::{content_hash, new_id};

pub use crate::schedule::WEEKDAYS;

fn validate_id(id: &str, kind: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 200
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        return Err(format!("Invalid {kind} id."));
    }
    Ok(())
}

pub const MAX_NAME: usize = 200;
pub const MAX_PROMPT: usize = 1_000_000;
pub const MAX_TRIGGERS: usize = 20;
pub const MAX_RUNS_PER_AUTOMATION: usize = 100;
pub const DEFAULT_MISSED_RUN_GRACE_MINUTES: i64 = 720;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerKind {
    Time,
    Provider(Provider),
}

impl TriggerKind {
    pub fn parse(id: &str) -> Option<Self> {
        if id == "time" {
            Some(Self::Time)
        } else {
            Provider::parse(id).map(Self::Provider)
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Provider(provider) => provider.id(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Time => "Scheduled",
            Self::Provider(provider) => provider.name(),
        }
    }

    pub fn all() -> impl Iterator<Item = Self> {
        std::iter::once(Self::Time).chain(Provider::ALL.into_iter().map(Self::Provider))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxEvent {
    DraftOpened,
    PullRequestOpened,
    IssueOpened,
    MergeRequestOpened,
    IssueCreated,
    PullRequestAppeared,
    WorkItemAppeared,
}

impl InboxEvent {
    pub const fn id(self) -> &'static str {
        match self {
            Self::DraftOpened => "draft_opened",
            Self::PullRequestOpened => "pull_request_opened",
            Self::IssueOpened => "issue_opened",
            Self::MergeRequestOpened => "merge_request_opened",
            Self::IssueCreated => "issue_created",
            Self::PullRequestAppeared => "pull_request_appeared",
            Self::WorkItemAppeared => "work_item_appeared",
        }
    }

    pub const fn label_for(self, provider: Provider) -> &'static str {
        match (provider, self) {
            (Provider::Jira, Self::IssueCreated) => "Issue appeared",
            (_, Self::DraftOpened) => "Draft opened",
            (_, Self::PullRequestOpened) => "Pull request opened",
            (_, Self::IssueOpened) => "Issue opened",
            (_, Self::MergeRequestOpened) => "Merge request opened",
            (_, Self::IssueCreated) => "Issue created",
            (_, Self::PullRequestAppeared) => "Pull request appeared",
            (_, Self::WorkItemAppeared) => "Work item appeared",
        }
    }

    pub const fn for_provider(provider: Provider) -> &'static [Self] {
        match provider {
            Provider::GitHub => &[
                Self::DraftOpened,
                Self::PullRequestOpened,
                Self::IssueOpened,
            ],
            Provider::GitLab => &[Self::MergeRequestOpened, Self::IssueOpened],
            Provider::Linear | Provider::Jira => &[Self::IssueCreated],
            Provider::AzureDevOps => &[Self::PullRequestAppeared, Self::WorkItemAppeared],
        }
    }

    pub fn from_item(item: &crate::inbox::Item) -> Option<Self> {
        match (item.provider, item.kind.as_str(), item.draft) {
            (Provider::GitHub, "pr", true) => Some(Self::DraftOpened),
            (Provider::GitHub, "pr", false) => Some(Self::PullRequestOpened),
            (Provider::GitHub | Provider::GitLab, "issue", _) => Some(Self::IssueOpened),
            (Provider::GitLab, "pr", _) => Some(Self::MergeRequestOpened),
            (Provider::Linear | Provider::Jira, _, _) => Some(Self::IssueCreated),
            (Provider::AzureDevOps, "pr", _) => Some(Self::PullRequestAppeared),
            (Provider::AzureDevOps, "issue", _) => Some(Self::WorkItemAppeared),
            _ => None,
        }
    }
}

pub fn trigger_choices(kind: &str) -> Vec<(String, String)> {
    match TriggerKind::parse(kind) {
        Some(TriggerKind::Time) => ScheduleKind::ALL
            .into_iter()
            .map(|k| (k.id().to_string(), k.label().to_string()))
            .collect(),
        Some(TriggerKind::Provider(provider)) => InboxEvent::for_provider(provider)
            .iter()
            .map(|e| (e.id().to_string(), e.label_for(provider).to_string()))
            .collect(),
        None => Vec::new(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "AutomationWire")]
pub struct Automation {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub model_settings: HashMap<String, String>,
    pub cwd: String,
    pub workspace_mode: String,
    #[serde(default)]
    pub worktree_cwd: String,
    #[serde(default)]
    pub session_folder_id: String,
    #[serde(default)]
    pub reuse_session: bool,
    pub runtime_mode: String,
    pub triggers: Vec<AutomationTrigger>,
    pub missed_run_grace_minutes: i64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub next_run_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_status: Option<RunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationWire {
    id: String,
    name: String,
    prompt: String,
    harness: String,
    model: String,
    #[serde(default)]
    model_settings: HashMap<String, String>,
    cwd: String,
    workspace_mode: String,
    #[serde(default)]
    worktree_cwd: String,
    #[serde(default)]
    session_folder_id: String,
    #[serde(default)]
    reuse_session: bool,
    runtime_mode: String,
    #[serde(default = "default_trigger_kind")]
    trigger_kind: String,
    #[serde(default)]
    trigger_event: String,
    #[serde(default = "default_schedule_kind")]
    schedule_kind: String,
    #[serde(default)]
    minute: i64,
    #[serde(default = "schedule::default_time")]
    time: String,
    #[serde(default = "schedule::default_day_of_week_i64")]
    day_of_week: i64,
    #[serde(default)]
    triggers: Option<Vec<AutomationTrigger>>,
    missed_run_grace_minutes: i64,
    #[serde(default = "default_true")]
    enabled: bool,
    next_run_at: i64,
    #[serde(default)]
    last_run_at: Option<i64>,
    #[serde(default)]
    last_run_status: Option<RunStatus>,
    #[serde(default)]
    last_run_error: Option<String>,
    #[serde(default)]
    last_session_id: Option<String>,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
}

impl From<AutomationWire> for Automation {
    fn from(wire: AutomationWire) -> Self {
        let triggers = wire.triggers.unwrap_or_else(|| {
            vec![AutomationTrigger {
                id: format!("{}:legacy", wire.id),
                kind: wire.trigger_kind.clone(),
                event: if wire.trigger_event.is_empty() {
                    wire.schedule_kind.clone()
                } else {
                    wire.trigger_event
                },
                schedule_kind: wire.schedule_kind,
                minute: wire.minute,
                time: wire.time,
                day_of_week: wire.day_of_week,
                repos: Vec::new(),
                repo: String::new(),
                branch: String::new(),
                actor: default_actor(),
            }]
        });
        Self {
            id: wire.id,
            name: wire.name,
            prompt: wire.prompt,
            harness: wire.harness,
            model: wire.model,
            model_settings: wire.model_settings,
            cwd: wire.cwd,
            workspace_mode: wire.workspace_mode,
            worktree_cwd: wire.worktree_cwd,
            session_folder_id: wire.session_folder_id,
            reuse_session: wire.reuse_session,
            runtime_mode: wire.runtime_mode,
            triggers,
            missed_run_grace_minutes: wire.missed_run_grace_minutes,
            enabled: wire.enabled,
            next_run_at: wire.next_run_at,
            last_run_at: wire.last_run_at,
            last_run_status: wire.last_run_status,
            last_run_error: wire.last_run_error,
            last_session_id: wire.last_session_id,
            created_at: wire.created_at,
            updated_at: wire.updated_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRun {
    pub id: String,
    pub automation_id: String,
    pub trigger: String,
    pub scheduled_for: i64,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    pub status: RunStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hash: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}
impl RunStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationTrigger {
    #[serde(default)]
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub event: String,
    #[serde(default = "default_schedule_kind")]
    pub schedule_kind: String,
    #[serde(default)]
    pub minute: i64,
    #[serde(default = "schedule::default_time")]
    pub time: String,
    #[serde(default = "schedule::default_day_of_week_i64")]
    pub day_of_week: i64,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default = "default_actor")]
    pub actor: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DueAutomationRun {
    pub automation: Automation,
    pub run: AutomationRun,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationEventClaim {
    pub event_key: String,
    pub event_kind: String,
    pub event: String,
    pub scheduled_for: i64,
    pub prompt: String,
}

#[derive(Clone, Debug, Default)]
pub struct PollResult {
    pub runs: Vec<DueAutomationRun>,
    pub event_projects: Vec<String>,
    pub failure: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_trigger_kind() -> String {
    "time".into()
}

fn default_schedule_kind() -> String {
    ScheduleKind::Weekdays.id().into()
}

fn default_actor() -> String {
    "anyone".into()
}

pub(crate) fn ensure_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automations (
           id TEXT PRIMARY KEY,
           definition_json TEXT NOT NULL,
           enabled INTEGER NOT NULL,
           next_run_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS automations_due_idx
           ON automations (enabled, next_run_at);
         CREATE TABLE IF NOT EXISTS automation_runs (
           id TEXT PRIMARY KEY,
           automation_id TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
           created_at INTEGER NOT NULL,
           run_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS automation_runs_history_idx
           ON automation_runs (automation_id, created_at DESC);
         CREATE TABLE IF NOT EXISTS automation_event_claims (
           automation_id TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
           event_key TEXT NOT NULL,
           created_at INTEGER NOT NULL,
           PRIMARY KEY (automation_id, event_key)
         );
         CREATE TABLE IF NOT EXISTS automation_prompts (
           hash TEXT PRIMARY KEY,
           prompt TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS automation_meta (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL
         );",
    )?;

    let mut columns = BTreeSet::new();
    let mut info = conn.prepare("SELECT name FROM pragma_table_info('automation_runs')")?;
    let names = info.query_map([], |row| row.get::<_, String>(0))?;
    for name in names {
        columns.insert(name?);
    }
    drop(info);

    let added_status = !columns.contains("status");
    if added_status {
        conn.execute(
            "ALTER TABLE automation_runs ADD COLUMN status TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !columns.contains("prompt_hash") {
        conn.execute(
            "ALTER TABLE automation_runs ADD COLUMN prompt_hash TEXT",
            [],
        )?;
    }
    if added_status {
        conn.execute(
            "UPDATE automation_runs
             SET status = CASE
                 WHEN json_valid(run_json) THEN COALESCE(json_extract(run_json, '$.status'), '')
                 ELSE ''
             END
             WHERE status = ''",
            [],
        )?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS automation_runs_status_idx
           ON automation_runs (status, created_at)",
        [],
    )?;

    let backfilled: Option<String> = conn
        .query_row(
            "SELECT value FROM automation_meta WHERE key = 'event_claims_backfilled'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if backfilled.is_none() {
        // Backfill claims once from pre-ledger run history; invalid legacy rows
        // must not prevent the store from opening.
        let mut statement =
            conn.prepare("SELECT automation_id, created_at, run_json FROM automation_runs")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut claims = Vec::new();
        for row in rows {
            let (automation_id, created_at, raw) = row?;
            if let Ok(run) = serde_json::from_str::<AutomationRun>(&raw) {
                if let Some(event_key) = run.event_key {
                    claims.push((automation_id, event_key, created_at));
                }
            }
        }
        drop(statement);
        for (automation_id, event_key, created_at) in claims {
            conn.execute(
                "INSERT OR IGNORE INTO automation_event_claims
                 (automation_id, event_key, created_at) VALUES (?1, ?2, ?3)",
                params![automation_id, event_key, created_at],
            )?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO automation_meta (key, value) VALUES ('event_claims_backfilled', '1')",
            [],
        )?;
    }
    Ok(())
}

fn validate_automation(input: &Automation, now: i64) -> Result<(), String> {
    validate_id(&input.id, "automation")?;
    if input.name.trim().is_empty() || input.name.len() > MAX_NAME {
        return Err("Automation name is required and must be under 200 characters.".into());
    }
    if input.prompt.trim().is_empty() || input.prompt.len() > MAX_PROMPT {
        return Err("Automation prompt is required.".into());
    }
    if input.cwd.trim().is_empty() {
        return Err("Choose a project for this automation.".into());
    }
    if !matches!(
        input.workspace_mode.as_str(),
        "current" | "worktree" | "existing"
    ) {
        return Err("Invalid automation workspace mode.".into());
    }
    if input.workspace_mode == "existing" {
        let path = input.worktree_cwd.trim();
        if path.is_empty() || path.len() > 1_000 {
            return Err("Choose an existing worktree for this automation.".into());
        }
    }
    if input.session_folder_id.len() > 80 {
        return Err("Invalid automation session folder.".into());
    }
    if !crate::agent::AccessMode::parse(&input.runtime_mode)
        .is_some_and(|mode| mode != crate::agent::AccessMode::ReadOnly)
    {
        return Err("Invalid automation run mode.".into());
    }
    if !(0..=43_200).contains(&input.missed_run_grace_minutes) {
        return Err("Invalid missed-run grace period.".into());
    }
    if input.next_run_at <= now {
        return Err("The next automation run must be in the future.".into());
    }
    if input.triggers.len() > MAX_TRIGGERS {
        return Err("Too many automation triggers.".into());
    }
    for trigger in &input.triggers {
        validate_trigger(trigger)?;
    }
    Ok(())
}

fn validate_trigger(trigger: &AutomationTrigger) -> Result<(), String> {
    let Some(kind) = TriggerKind::parse(&trigger.kind) else {
        return Err("Invalid automation trigger.".into());
    };
    if trigger.event.len() > 200
        || trigger.repo.len() > 400
        || trigger.branch.len() > 400
        || trigger.actor.len() > 200
        || trigger.repos.len() > 50
        || trigger.repos.iter().any(|repo| repo.len() > 400)
    {
        return Err("Invalid automation trigger event.".into());
    }
    match kind {
        TriggerKind::Time => {
            schedule::validate(
                &trigger.schedule_kind,
                trigger.minute,
                &trigger.time,
                trigger.day_of_week,
            )
            .map_err(|_| "Invalid automation schedule or time.".to_string())?;
        }
        TriggerKind::Provider(provider) => {
            if !InboxEvent::for_provider(provider)
                .iter()
                .any(|event| event.id() == trigger.event)
            {
                return Err("Invalid automation trigger event.".into());
            }
            let actor = trigger.actor.trim();
            if !actor.is_empty() && !actor.eq_ignore_ascii_case("anyone") {
                return Err(
                    "Filtering event triggers by a specific actor is not supported yet; use \"anyone\"."
                        .into(),
                );
            }
        }
    }
    Ok(())
}

fn normalize_triggers(triggers: &mut [AutomationTrigger]) {
    for trigger in triggers {
        if trigger.id.trim().is_empty() {
            trigger.id = new_id();
        }
        trigger.event = trigger.event.trim().to_string();
        trigger.repo = trigger.repo.trim().to_string();
        trigger.branch = trigger.branch.trim().to_string();
        trigger.actor = default_actor();
        trigger.repos = trigger
            .repos
            .iter()
            .map(|repo| repo.trim().to_string())
            .filter(|repo| !repo.is_empty())
            .collect();
    }
}

fn parse_automation(value: &str) -> Result<Automation, String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

fn list_with_warnings(conn: &Connection) -> Result<(Vec<Automation>, Option<String>), String> {
    let mut statement = conn
        .prepare("SELECT id, definition_json FROM automations ORDER BY updated_at DESC, id")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?;
    let mut automations = Vec::new();
    let mut warning = None;
    for row in rows {
        let (id, raw) = row.map_err(|error| error.to_string())?;
        match parse_automation(&raw) {
            Ok(automation) => automations.push(automation),
            Err(error) => {
                warning
                    .get_or_insert_with(|| format!("Skipped unreadable automation {id}: {error}"));
            }
        }
    }
    Ok((automations, warning))
}

fn get(conn: &Connection, id: &str) -> Result<Option<Automation>, String> {
    let raw = conn
        .query_row(
            "SELECT definition_json FROM automations WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    raw.as_deref().map(parse_automation).transpose()
}

fn write_automation(conn: &Connection, automation: &Automation) -> Result<(), String> {
    let raw = serde_json::to_string(automation).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO automations (id, definition_json, enabled, next_run_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
           definition_json = excluded.definition_json,
           enabled = excluded.enabled,
           next_run_at = excluded.next_run_at,
           updated_at = excluded.updated_at",
        params![
            automation.id,
            raw,
            automation.enabled,
            automation.next_run_at,
            automation.updated_at
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn write_run(conn: &Connection, run: &AutomationRun) -> Result<(), String> {
    let mut stored = run.clone();
    let prompt_hash = if run.status == RunStatus::Pending {
        if let Some(prompt) = run.prompt.as_deref() {
            let hash = content_hash(prompt);
            conn.execute(
                "INSERT OR IGNORE INTO automation_prompts (hash, prompt) VALUES (?1, ?2)",
                params![hash, prompt],
            )
            .map_err(|error| error.to_string())?;
            Some(hash)
        } else {
            run.prompt_hash.clone()
        }
    } else {
        None
    };
    stored.prompt = None;
    stored.prompt_hash = prompt_hash.clone();
    let raw = serde_json::to_string(&stored).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO automation_runs (id, automation_id, created_at, status, prompt_hash, run_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
           status = excluded.status,
           prompt_hash = excluded.prompt_hash,
           run_json = excluded.run_json",
        params![
            run.id,
            run.automation_id,
            run.created_at,
            run.status.as_str(),
            prompt_hash,
            raw
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn read_prompt(conn: &Connection, hash: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT prompt FROM automation_prompts WHERE hash = ?1",
        [hash],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())
}

fn prune_prompts(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "DELETE FROM automation_prompts
         WHERE hash NOT IN (
           SELECT prompt_hash FROM automation_runs
           WHERE prompt_hash IS NOT NULL AND status = 'pending'
         )",
        [],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn new_run(
    automation_id: &str,
    trigger: &str,
    scheduled_for: i64,
    now: i64,
    prompt: &str,
) -> AutomationRun {
    AutomationRun {
        id: new_id(),
        automation_id: automation_id.to_string(),
        trigger: trigger.to_string(),
        scheduled_for,
        created_at: now,
        started_at: None,
        completed_at: None,
        status: RunStatus::Pending,
        session_id: None,
        error: None,
        event_key: None,
        event_kind: None,
        event: None,
        prompt: Some(prompt.to_string()),
        prompt_hash: None,
    }
}

fn new_event_run(
    automation_id: &str,
    event_key: &str,
    event_kind: &str,
    event: &str,
    scheduled_for: i64,
    now: i64,
    prompt: &str,
) -> AutomationRun {
    let mut run = new_run(automation_id, "event", scheduled_for, now, prompt);
    run.event_key = Some(event_key.to_string());
    run.event_kind = Some(event_kind.to_string());
    run.event = Some(event.to_string());
    run
}

fn validate_event_key(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 400
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'/' | b'.')
        })
    {
        return Err("Invalid automation event key.".into());
    }
    Ok(())
}

fn list_runs(conn: &Connection, automation_id: &str) -> Result<Vec<AutomationRun>, String> {
    let mut statement = conn
        .prepare(
            "SELECT run_json FROM automation_runs WHERE automation_id = ?1
             ORDER BY created_at DESC, rowid DESC LIMIT ?2",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(
            params![automation_id, MAX_RUNS_PER_AUTOMATION as i64],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?;
    let mut runs = Vec::new();
    for row in rows {
        let value = row.map_err(|error| error.to_string())?;
        if let Ok(run) = serde_json::from_str::<AutomationRun>(&value) {
            runs.push(run);
        }
    }
    Ok(runs)
}

fn trim_history(conn: &Connection, automation_id: &str) -> Result<(), String> {
    let mut statement = conn
        .prepare(
            "SELECT id, status, run_json FROM automation_runs WHERE automation_id = ?1
             ORDER BY created_at DESC, rowid DESC",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([automation_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    let mut delete_ids = Vec::new();
    for (index, row) in rows.enumerate() {
        let (id, status, raw) = row.map_err(|error| error.to_string())?;
        if index < MAX_RUNS_PER_AUTOMATION {
            continue;
        }
        let finished = if !status.is_empty() {
            !matches!(status.as_str(), "pending" | "running")
        } else if let Ok(run) = serde_json::from_str::<AutomationRun>(&raw) {
            run.status.is_finished()
        } else {
            false
        };
        if finished {
            delete_ids.push(id);
        }
    }
    drop(statement);
    for id in delete_ids {
        conn.execute("DELETE FROM automation_runs WHERE id = ?1", [id])
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn apply_run_summary(automation: &mut Automation, run: &AutomationRun) {
    if automation
        .last_run_at
        .is_none_or(|last_run_at| run.created_at >= last_run_at)
    {
        automation.last_run_at = Some(run.created_at);
        automation.last_run_status = Some(run.status);
        automation.last_run_error = run.error.clone();
        if run.session_id.is_some() {
            automation.last_session_id = run.session_id.clone();
        }
    }
}

enum Db<'a> {
    Owned(Connection),
    Borrowed(&'a mut Connection),
}

impl Db<'_> {
    fn conn(&self) -> &Connection {
        match self {
            Self::Owned(conn) => conn,
            Self::Borrowed(conn) => conn,
        }
    }

    fn conn_mut(&mut self) -> &mut Connection {
        match self {
            Self::Owned(conn) => conn,
            Self::Borrowed(conn) => conn,
        }
    }
}

/// Access to the automation tables and run ledger, sharing the session store's
/// connection in production or opening a standalone database in tests.
pub struct Service<'a> {
    db: Db<'a>,
}

impl Service<'static> {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(|e| e.to_string())?;
        ensure_tables(&conn).map_err(|e| e.to_string())?;
        Ok(Self {
            db: Db::Owned(conn),
        })
    }
}

impl<'a> Service<'a> {
    pub(crate) fn on(conn: &'a mut Connection) -> Self {
        Self {
            db: Db::Borrowed(conn),
        }
    }

    pub fn list(&mut self) -> Result<Vec<Automation>, String> {
        Ok(list_with_warnings(self.db.conn())?.0)
    }

    pub fn list_report(&mut self) -> Result<(Vec<Automation>, Option<String>), String> {
        list_with_warnings(self.db.conn())
    }

    pub fn upsert(&mut self, mut automation: Automation) -> Result<Automation, String> {
        let now = crate::time::now_ms() as i64;
        validate_automation(&automation, now)?;
        normalize_triggers(&mut automation.triggers);
        self.store(automation, now)
    }

    fn store(&mut self, mut automation: Automation, now: i64) -> Result<Automation, String> {
        automation.name = automation.name.trim().to_string();
        automation.session_folder_id = automation.session_folder_id.trim().to_string();
        automation.worktree_cwd = if automation.workspace_mode == "existing" {
            automation.worktree_cwd.trim().to_string()
        } else {
            String::new()
        };
        let conn = self.db.conn();
        let previous = get(conn, &automation.id)?;
        automation.created_at = previous
            .as_ref()
            .map(|value| value.created_at)
            .unwrap_or(now);
        automation.updated_at = now;
        automation.last_run_at = previous.as_ref().and_then(|value| value.last_run_at);
        automation.last_run_status = previous.as_ref().and_then(|value| value.last_run_status);
        automation.last_run_error = previous
            .as_ref()
            .and_then(|value| value.last_run_error.clone());
        automation.last_session_id = previous.and_then(|value| value.last_session_id);
        write_automation(conn, &automation)?;
        Ok(automation)
    }

    pub fn delete(&mut self, id: &str) -> Result<(), String> {
        validate_id(id, "automation")?;
        let conn = self.db.conn();
        conn.execute("DELETE FROM automations WHERE id = ?1", [id])
            .map_err(|error| error.to_string())?;
        prune_prompts(conn)?;
        Ok(())
    }

    pub fn runs(&mut self, automation_id: &str) -> Result<Vec<AutomationRun>, String> {
        validate_id(automation_id, "automation")?;
        let mut runs = list_runs(self.db.conn(), automation_id)?;
        for run in &mut runs {
            run.prompt = None;
            run.prompt_hash = None;
        }
        Ok(runs)
    }

    pub fn recover(
        &mut self,
        started_before: i64,
        now: i64,
    ) -> Result<Vec<DueAutomationRun>, String> {
        Ok(self.recover_with_warnings(started_before, now)?.0)
    }

    fn recover_with_warnings(
        &mut self,
        started_before: i64,
        now: i64,
    ) -> Result<(Vec<DueAutomationRun>, Option<String>), String> {
        let conn = self.db.conn_mut();
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let mut statement = tx
            .prepare(
                "SELECT id, run_json FROM automation_runs
                 WHERE (status IN ('pending', 'running')
                        OR (status = '' AND json_valid(run_json)
                            AND json_extract(run_json, '$.status') IN ('pending', 'running')))
                   AND created_at <= ?1
                 ORDER BY created_at, id",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([started_before], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        let mut runs = Vec::new();
        let mut warning = None;
        for row in rows {
            let (id, raw) = row.map_err(|error| error.to_string())?;
            match serde_json::from_str::<AutomationRun>(&raw) {
                Ok(run) => runs.push(run),
                Err(error) => {
                    warning.get_or_insert_with(|| {
                        format!("Skipped unreadable automation run {id}: {error}")
                    });
                }
            }
        }
        drop(statement);

        let mut due = Vec::new();
        let mut changed_automation_ids = Vec::new();
        for mut run in runs {
            if run.status.is_finished() {
                continue;
            }
            let Some(mut automation) = (match get(&tx, &run.automation_id) {
                Ok(automation) => automation,
                Err(error) => {
                    warning.get_or_insert_with(|| {
                        format!(
                            "Skipped recovery for unreadable automation {}: {error}",
                            run.automation_id
                        )
                    });
                    continue;
                }
            }) else {
                continue;
            };
            if run.status == RunStatus::Running {
                run.status = RunStatus::Cancelled;
                run.completed_at = Some(now);
                run.error = Some("Interrupted when MonoCode last stopped.".into());
                apply_run_summary(&mut automation, &run);
                write_run(&tx, &run)?;
                write_automation(&tx, &automation)?;
                changed_automation_ids.push(run.automation_id.clone());
                continue;
            }
            if run.prompt.is_none() {
                if let Some(hash) = run.prompt_hash.as_deref() {
                    run.prompt = read_prompt(&tx, hash)?;
                }
            }
            if run.prompt.is_none() && run.trigger != "event" {
                run.prompt = Some(automation.prompt.clone());
            }
            if run.trigger == "event"
                && run
                    .prompt
                    .as_deref()
                    .is_none_or(|prompt| prompt.trim().is_empty())
            {
                run.status = RunStatus::Failed;
                run.completed_at = Some(now);
                run.error = Some("The Inbox event prompt was not available after restart.".into());
                apply_run_summary(&mut automation, &run);
                write_run(&tx, &run)?;
                write_automation(&tx, &automation)?;
                changed_automation_ids.push(run.automation_id.clone());
                continue;
            }
            due.push(DueAutomationRun { automation, run });
        }
        changed_automation_ids.sort();
        changed_automation_ids.dedup();
        for automation_id in changed_automation_ids {
            trim_history(&tx, &automation_id)?;
        }
        prune_prompts(&tx)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok((due, warning))
    }

    pub fn run_now(&mut self, automation_id: &str, now: i64) -> Result<AutomationRun, String> {
        validate_id(automation_id, "automation")?;
        let conn = self.db.conn_mut();
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let mut automation =
            get(&tx, automation_id)?.ok_or_else(|| "Automation not found.".to_string())?;
        let run = new_run(automation_id, "manual", now, now, &automation.prompt);
        automation.last_run_at = Some(now);
        automation.last_run_status = Some(run.status);
        automation.last_run_error = None;
        write_run(&tx, &run)?;
        write_automation(&tx, &automation)?;
        trim_history(&tx, automation_id)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(run)
    }

    pub fn claim_event(
        &mut self,
        automation_id: &str,
        claim: AutomationEventClaim,
        now: i64,
    ) -> Result<Option<DueAutomationRun>, String> {
        validate_id(automation_id, "automation")?;
        validate_event_key(&claim.event_key)?;
        if Provider::parse(&claim.event_kind).is_none() {
            return Err("Invalid automation trigger.".into());
        }
        if claim.event.is_empty() || claim.event.len() > 200 {
            return Err("Invalid automation trigger event.".into());
        }
        if claim.prompt.trim().is_empty() || claim.prompt.len() > MAX_PROMPT + 10_000 {
            return Err("Invalid automation run prompt.".into());
        }
        let scheduled_for = if claim.scheduled_for > 0 {
            claim.scheduled_for
        } else {
            now
        };
        let conn = self.db.conn_mut();
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let mut automation =
            get(&tx, automation_id)?.ok_or_else(|| "Automation not found.".to_string())?;
        if !automation.enabled || !automation.matches_event(&claim.event_kind, &claim.event) {
            tx.rollback().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let claimed = tx
            .execute(
                "INSERT OR IGNORE INTO automation_event_claims
             (automation_id, event_key, created_at) VALUES (?1, ?2, ?3)",
                params![automation_id, claim.event_key, now],
            )
            .map_err(|error| error.to_string())?;
        if claimed == 0 {
            tx.rollback().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let run = new_event_run(
            automation_id,
            &claim.event_key,
            &claim.event_kind,
            &claim.event,
            scheduled_for,
            now,
            &claim.prompt,
        );
        automation.last_run_at = Some(now);
        automation.last_run_status = Some(run.status);
        automation.last_run_error = None;
        write_run(&tx, &run)?;
        write_automation(&tx, &automation)?;
        trim_history(&tx, automation_id)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(DueAutomationRun { automation, run }))
    }

    pub fn update_run(
        &mut self,
        run_id: &str,
        status: RunStatus,
        session_id: Option<String>,
        error: Option<String>,
        now: i64,
    ) -> Result<AutomationRun, String> {
        validate_id(run_id, "automation run")?;
        if let Some(session_id) = session_id.as_deref() {
            validate_id(session_id, "session")?;
        }
        let conn = self.db.conn_mut();
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let raw = tx
            .query_row(
                "SELECT run_json FROM automation_runs WHERE id = ?1",
                [&run_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Automation run not found.".to_string())?;
        let mut run: AutomationRun =
            serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        run.status = status;
        if run.status == RunStatus::Running && run.started_at.is_none() {
            run.started_at = Some(now);
        }
        if run.status.is_finished() {
            run.completed_at = Some(now);
        }
        if session_id.is_some() {
            run.session_id = session_id;
        }
        run.error = error.filter(|value| !value.trim().is_empty());
        let mut automation =
            get(&tx, &run.automation_id)?.ok_or_else(|| "Automation not found.".to_string())?;
        apply_run_summary(&mut automation, &run);
        write_run(&tx, &run)?;
        write_automation(&tx, &automation)?;
        trim_history(&tx, &run.automation_id)?;
        prune_prompts(&tx)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(run)
    }
}

impl AutomationTrigger {
    pub fn new(kind: &str, event: &str) -> Self {
        Self {
            id: new_id(),
            kind: kind.into(),
            event: event.into(),
            schedule_kind: ScheduleKind::parse(event)
                .unwrap_or(ScheduleKind::Weekdays)
                .id()
                .into(),
            minute: 0,
            time: schedule::default_time(),
            day_of_week: schedule::DEFAULT_DAY_OF_WEEK as i64,
            repos: Vec::new(),
            repo: String::new(),
            branch: String::new(),
            actor: default_actor(),
        }
    }

    pub fn is_time(&self) -> bool {
        self.kind == "time"
    }

    pub fn label(&self) -> String {
        if !self.is_time() {
            return event_label(&self.kind, &self.event);
        }
        schedule::label(
            &self.schedule_kind,
            self.minute.max(0) as u32,
            &self.time,
            self.day_of_week.max(0) as u32,
        )
    }

    /// Calendar arithmetic in the user's time zone, including daylight-saving changes.
    pub fn next_at(&self, after: i64) -> i64 {
        schedule::next_at(
            &self.schedule_kind,
            self.minute,
            &self.time,
            self.day_of_week,
            after,
        )
    }
}

pub fn event_label(kind: &str, event: &str) -> String {
    if let Some(provider) = Provider::parse(kind) {
        if let Some(known) = InboxEvent::for_provider(provider)
            .iter()
            .find(|known| known.id() == event)
        {
            return known.label_for(provider).to_owned();
        }
    }
    match event {
        "draft_opened" => "Draft opened",
        "pull_request_opened" => "Pull request opened",
        "issue_opened" => "Issue opened",
        "merge_request_opened" => "Merge request opened",
        "issue_created" => "Issue created",
        "pull_request_appeared" => "Pull request appeared",
        "work_item_appeared" => "Work item appeared",
        "pull_request_merged" => "Pull request merged",
        "pull_request_review_requested" => "Review requested",
        "issue_assigned" => "Issue assigned",
        "check_failed" => "Check failed",
        _ => event,
    }
    .to_owned()
}

pub fn next_run_at(triggers: &[AutomationTrigger], after: i64) -> i64 {
    triggers
        .iter()
        .filter(|t| t.is_time())
        .map(|t| t.next_at(after))
        .min()
        .unwrap_or_else(|| after.saturating_add(365 * 86_400_000))
}

impl Automation {
    pub fn new(cwd: String, harness: String, model: String) -> Self {
        let now = crate::time::now_ms() as i64;
        Self {
            id: new_id(),
            name: String::new(),
            prompt: String::new(),
            harness,
            model,
            model_settings: HashMap::new(),
            cwd,
            workspace_mode: "worktree".into(),
            worktree_cwd: String::new(),
            session_folder_id: String::new(),
            reuse_session: false,
            runtime_mode: "auto".into(),
            triggers: Vec::new(),
            missed_run_grace_minutes: DEFAULT_MISSED_RUN_GRACE_MINUTES,
            enabled: true,
            next_run_at: now.saturating_add(365 * 86_400_000),
            last_run_at: None,
            last_run_status: None,
            last_run_error: None,
            last_session_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn has_time_trigger(&self) -> bool {
        self.triggers.iter().any(AutomationTrigger::is_time)
    }

    pub fn has_event_trigger(&self) -> bool {
        self.triggers.iter().any(|trigger| !trigger.is_time())
    }

    pub fn matches_event(&self, kind: &str, event: &str) -> bool {
        self.triggers
            .iter()
            .any(|trigger| trigger.kind == kind && trigger.event == event)
    }

    pub fn sync_triggers(&mut self, now: i64) {
        self.next_run_at = next_run_at(&self.triggers, now);
    }

    pub fn trigger_label(&self) -> String {
        match self.triggers.len() {
            0 => "Manual only".into(),
            1 => self.triggers[0].label(),
            count => format!("{} + {} more", self.triggers[0].label(), count - 1),
        }
    }
}

impl Service<'_> {
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<Automation, String> {
        let mut automation = get(self.db.conn(), id)?.ok_or("Automation not found.")?;
        automation.enabled = enabled;
        let now = crate::time::now_ms() as i64;
        automation.sync_triggers(now);
        self.store(automation, now)
    }

    /// Runs optional startup recovery and claims all due time triggers in a
    /// single definition pass, returning active event-automation projects too.
    pub fn poll(&mut self, recover_before: Option<i64>, now: i64) -> Result<PollResult, String> {
        let mut result = PollResult::default();
        if let Some(cutoff) = recover_before {
            let (recovered, warning) = self.recover_with_warnings(cutoff, now)?;
            result.runs.extend(recovered);
            if let Some(warning) = warning {
                result.failure.get_or_insert(warning);
            }
        }
        let (automations, warning) = list_with_warnings(self.db.conn())?;
        if let Some(warning) = warning {
            result.failure.get_or_insert(warning);
        }
        let mut projects = BTreeSet::new();
        for automation in &automations {
            if automation.enabled
                && automation.has_event_trigger()
                && !automation.cwd.trim().is_empty()
            {
                projects.insert(automation.cwd.clone());
            }
        }
        result.event_projects = projects.into_iter().collect();
        let (due, claim_failure) = self.claim_due_list(automations, now);
        result.runs.extend(due);
        if let Some(error) = claim_failure {
            result.failure.get_or_insert(error);
        }
        Ok(result)
    }

    /// Atomically claims due occurrences for each enabled scheduled automation,
    /// coalescing multiple missed in-grace occurrences into one latest pending run.
    pub fn claim_due(
        &mut self,
        now: i64,
    ) -> Result<(Vec<DueAutomationRun>, Option<String>), String> {
        let (automations, warning) = list_with_warnings(self.db.conn())?;
        let (due, claim_failure) = self.claim_due_list(automations, now);
        Ok((due, claim_failure.or(warning)))
    }

    fn claim_due_list(
        &mut self,
        automations: Vec<Automation>,
        now: i64,
    ) -> (Vec<DueAutomationRun>, Option<String>) {
        let mut due = Vec::new();
        let mut failure = None;
        for automation in automations {
            if !automation.enabled || !automation.has_time_trigger() || automation.next_run_at > now
            {
                continue;
            }
            match self.claim_automation_due(&automation, now) {
                Ok(Some(claim)) => due.push(claim),
                Ok(None) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        (due, failure)
    }

    fn claim_automation_due(
        &mut self,
        automation: &Automation,
        now: i64,
    ) -> Result<Option<DueAutomationRun>, String> {
        let mut occurrences = Vec::new();
        let mut cursor = automation.next_run_at;
        for _ in 0..1000 {
            if cursor > now {
                break;
            }
            let next = next_run_at(&automation.triggers, cursor);
            if next <= cursor {
                break;
            }
            occurrences.push(cursor);
            cursor = next;
        }
        if occurrences.is_empty() {
            return Ok(None);
        }

        let conn = self.db.conn_mut();
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let claimed = tx
            .execute(
                "UPDATE automations SET next_run_at = ?1
                 WHERE id = ?2 AND enabled = 1 AND next_run_at = ?3 AND next_run_at <= ?4",
                params![cursor, automation.id, automation.next_run_at, now],
            )
            .map_err(|error| error.to_string())?;
        if claimed == 0 {
            tx.rollback().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let mut current =
            get(&tx, &automation.id)?.ok_or_else(|| "Automation not found.".to_string())?;
        current.next_run_at = cursor;

        let grace_ms = current.missed_run_grace_minutes.saturating_mul(60_000);
        let all_caught_up = cursor > now;
        let last_ix = occurrences.len() - 1;
        let keep_from = occurrences.len().saturating_sub(MAX_RUNS_PER_AUTOMATION);
        let mut dispatched = None;

        for (ix, &scheduled_for) in occurrences.iter().enumerate().skip(keep_from) {
            let in_grace = now.saturating_sub(scheduled_for) <= grace_ms;
            let mut run = new_run(
                &current.id,
                "scheduled",
                scheduled_for,
                now,
                &current.prompt,
            );
            if ix == last_ix && all_caught_up && in_grace {
                dispatched = Some(run.clone());
            } else {
                run.status = RunStatus::Skipped;
                run.completed_at = Some(now);
                run.error = Some(if in_grace {
                    "Coalesced into a newer scheduled occurrence.".into()
                } else {
                    "Missed the scheduled run beyond its grace period.".into()
                });
            }
            current.last_run_at = Some(now);
            current.last_run_status = Some(run.status);
            current.last_run_error = run.error.clone();
            write_run(&tx, &run)?;
        }

        write_automation(&tx, &current)?;
        trim_history(&tx, &current.id)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(dispatched.map(|run| DueAutomationRun {
            automation: current,
            run,
        }))
    }
}

/// Matches the Inbox appeared-event filters before using the durable claim
/// ledger. Polling, restarting and overlapping refreshes cannot rerun an item.
/// A failed match leaves its Inbox item retryable while successful claims are
/// still returned for dispatch. The ledger makes retries of partial batches safe.
pub fn claim_inbox_events_retry(
    service: &mut Service<'_>,
    items: &[crate::inbox::Item],
    now: i64,
) -> Result<(Vec<DueAutomationRun>, Vec<crate::inbox::Item>), String> {
    let automations = service.list()?;
    let mut claimed = Vec::new();
    let mut retry = Vec::new();
    for item in items {
        let Some(event) = InboxEvent::from_item(item) else {
            continue;
        };
        let event = event.id();
        let event_key = item.event_key();
        for automation in &automations {
            if !automation.enabled {
                continue;
            }
            let tracker_without_project =
                item.provider.is_tracker() && item.project_path.trim().is_empty();
            use crate::util::paths::path_key;
            if !tracker_without_project && path_key(&item.project_path) != path_key(&automation.cwd)
            {
                continue;
            }
            let trigger = automation.triggers.iter().find(|trigger| {
                if trigger.kind != item.provider.id() || trigger.event != event {
                    return false;
                }
                let actor = trigger.actor.trim();
                if !actor.is_empty() && !actor.eq_ignore_ascii_case("anyone") {
                    return false;
                }
                let repos: Vec<_> = trigger
                    .repos
                    .iter()
                    .chain(std::iter::once(&trigger.repo))
                    .map(|repo| repo.trim())
                    .filter(|repo| !repo.is_empty())
                    .collect();
                repos.is_empty()
                    || repos
                        .iter()
                        .any(|repo| repo.eq_ignore_ascii_case(item.repo.trim()))
            });
            let Some(trigger) = trigger else {
                continue;
            };
            let provider = item.provider.label();
            let kind = if item.provider.is_tracker() || item.kind != "pr" {
                "issue"
            } else {
                item.provider.change_request()
            };
            let reference = if item.provider.is_tracker() {
                if item.identifier.trim().is_empty() {
                    format!("{provider} #{}", item.number)
                } else {
                    item.identifier.trim().to_string()
                }
            } else {
                format!("#{}", item.number)
            };
            let title = if item.title.trim().is_empty() {
                if item.provider.is_tracker() {
                    reference.clone()
                } else {
                    format!("{provider} {kind} #{}", item.number)
                }
            } else {
                item.title.trim().to_string()
            };
            let mut prompt = format!(
                "{}\n\nWork on this {provider} {kind}:\n\n{reference} {title}",
                automation.prompt.trim()
            );
            if !item.url.trim().is_empty() {
                prompt.push('\n');
                prompt.push_str(item.url.trim());
            }
            let created = crate::inbox::timestamp_ms(&item.created_at);
            let occurred_at = if created != 0 {
                created
            } else {
                item.updated_ms()
            };
            match service.claim_event(
                &automation.id,
                AutomationEventClaim {
                    event_key: event_key.clone(),
                    event_kind: trigger.kind.clone(),
                    event: trigger.event.clone(),
                    scheduled_for: if occurred_at == 0 { now } else { occurred_at },
                    prompt,
                },
                now,
            ) {
                Ok(Some(run)) => claimed.push(run),
                Ok(None) => {}
                Err(_) => {
                    if !retry
                        .iter()
                        .any(|existing: &crate::inbox::Item| existing == item)
                    {
                        retry.push(item.clone());
                    }
                }
            }
        }
    }
    Ok((claimed, retry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn claim_inbox_events(
        service: &mut Service,
        items: &[crate::inbox::Item],
        now: i64,
    ) -> Result<Vec<DueAutomationRun>, String> {
        claim_inbox_events_retry(service, items, now).map(|(runs, _)| runs)
    }

    fn local_at(value: &str) -> i64 {
        let naive = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S").unwrap();
        chrono::Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap()
            .timestamp_millis()
    }
    fn save(service: &mut Service, triggers: Vec<AutomationTrigger>) -> Automation {
        let mut draft = Automation::new("/repo".into(), "codex".into(), "model".into());
        draft.name = "Review work".into();
        draft.prompt = "Review the change and implement safe fixes.".into();
        draft.triggers = triggers;
        draft.sync_triggers(crate::time::now_ms() as i64);
        service.upsert(draft).unwrap()
    }
    fn item(number: i64) -> crate::inbox::Item {
        crate::inbox::Item {
            provider: crate::inbox::Provider::GitHub,
            kind: "pr".into(),
            repo: "acme/app".into(),
            project_path: "/repo".into(),
            number,
            title: format!("Change {number}"),
            url: format!("https://github.com/acme/app/pull/{number}"),
            created_at: "2026-09-19T10:00:00Z".into(),
            ..Default::default()
        }
    }

    #[test]
    fn schedules_skip_weekends_and_advance_exact_occurrence_boundaries() {
        let hourly = AutomationTrigger {
            minute: 15,
            ..AutomationTrigger::new("time", "hourly")
        };
        assert_eq!(
            hourly.next_at(local_at("2026-09-19T10:20:00")),
            local_at("2026-09-19T11:15:00")
        );
        assert_eq!(
            hourly.next_at(local_at("2026-09-19T10:15:00")),
            local_at("2026-09-19T11:15:00")
        );
        let weekdays = AutomationTrigger::new("time", "weekdays");
        assert_eq!(
            weekdays.next_at(local_at("2026-09-18T10:00:00")),
            local_at("2026-09-21T09:00:00")
        );
        let daily = AutomationTrigger {
            time: "18:00".into(),
            ..AutomationTrigger::new("time", "daily")
        };
        assert_eq!(
            daily.next_at(local_at("2026-09-19T10:00:00")),
            local_at("2026-09-19T18:00:00")
        );
        assert_eq!(
            daily.next_at(local_at("2026-09-19T18:00:00")),
            local_at("2026-09-20T18:00:00")
        );
        assert_eq!(
            next_run_at(&[weekdays, daily], local_at("2026-09-19T10:00:00")),
            local_at("2026-09-19T18:00:00")
        );
    }

    #[test]
    fn inbox_claims_filter_projects_repositories_and_actors_and_dedupe_across_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.sqlite");
        let mut service = Service::open(&path).unwrap();
        let trigger = AutomationTrigger {
            repos: vec!["ACME/App".into()],
            ..AutomationTrigger::new("github", "pull_request_opened")
        };
        let automation = save(&mut service, vec![trigger]);
        let mut wrong = item(1);
        wrong.project_path = "/another".into();
        assert!(
            claim_inbox_events(&mut service, &[wrong], crate::time::now_ms() as i64)
                .unwrap()
                .is_empty()
        );
        let mut wrong = item(2);
        wrong.repo = "acme/other".into();
        assert!(
            claim_inbox_events(&mut service, &[wrong], crate::time::now_ms() as i64)
                .unwrap()
                .is_empty()
        );
        let claims = claim_inbox_events(
            &mut service,
            &[item(3), item(3)],
            crate::time::now_ms() as i64,
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(
            claims[0].run.event_key.as_deref(),
            Some("github:pr:acme/app:3")
        );
        assert!(claims[0]
            .run
            .prompt
            .as_deref()
            .unwrap()
            .contains("Work on this GitHub pull request:"));
        drop(service);
        let mut service = Service::open(&path).unwrap();
        assert!(
            claim_inbox_events(&mut service, &[item(3)], crate::time::now_ms() as i64)
                .unwrap()
                .is_empty()
        );
        let mut draft = automation;
        draft.triggers[0].actor = "someone".into();
        draft.sync_triggers(crate::time::now_ms() as i64);
        let err = service.upsert(draft).unwrap_err();
        assert!(err.contains("actor"), "{err}");
    }

    #[test]
    fn toggling_an_automation_saved_with_a_trigger_actor_still_works() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        let mut legacy = save(
            &mut service,
            vec![AutomationTrigger::new("github", "pull_request_opened")],
        );
        legacy.triggers[0].actor = "someone".into();
        write_automation(service.db.conn(), &legacy).unwrap();

        let disabled = service.set_enabled(&legacy.id, false).unwrap();
        assert!(!disabled.enabled);
        let enabled = service.set_enabled(&legacy.id, true).unwrap();
        assert!(enabled.enabled);
        assert_eq!(enabled.triggers[0].actor, "someone");
    }

    #[test]
    fn failed_event_in_batch_keeps_successes_dispatchable_and_failed_item_retryable() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        save(
            &mut service,
            vec![AutomationTrigger::new("github", "pull_request_opened")],
        );
        let mut invalid = item(2);
        invalid.url = "x".repeat(MAX_PROMPT + 10_001);
        let (claims, retry) = claim_inbox_events_retry(
            &mut service,
            &[item(1), invalid],
            crate::time::now_ms() as i64,
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].number, 2);
        let (claims, retry) = claim_inbox_events_retry(
            &mut service,
            &[item(1), item(2)],
            crate::time::now_ms() as i64,
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        assert!(retry.is_empty());
        assert_eq!(
            claims[0].run.event_key.as_deref(),
            Some("github:pr:acme/app:2")
        );
    }

    #[test]
    fn recovery_returns_pending_prompts_and_cancels_interrupted_running_runs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.sqlite");
        let mut service = Service::open(&path).unwrap();
        let automation = save(&mut service, vec![]);
        let now = crate::time::now_ms() as i64;
        let pending = service.run_now(&automation.id, now).unwrap();
        let running = service.run_now(&automation.id, now + 1).unwrap();
        service
            .update_run(
                &running.id,
                RunStatus::Running,
                Some("session-1".into()),
                None,
                now + 2,
            )
            .unwrap();
        drop(service);
        let mut service = Service::open(&path).unwrap();
        let recovery = service.recover(now + 10, now + 20).unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].run.id, pending.id);
        assert_eq!(
            recovery[0].run.prompt.as_deref(),
            Some(automation.prompt.as_str())
        );
        let history = service.runs(&automation.id).unwrap();
        let interrupted = history.iter().find(|run| run.id == running.id).unwrap();
        assert_eq!(interrupted.status, RunStatus::Cancelled);
        assert_eq!(interrupted.session_id.as_deref(), Some("session-1"));
        assert!(interrupted
            .error
            .as_deref()
            .unwrap()
            .contains("Interrupted"));
    }

    #[test]
    fn due_poll_preserves_successful_claims_when_a_later_transaction_fails() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        let mut healthy = save(&mut service, vec![AutomationTrigger::new("time", "daily")]);
        let mut failing = save(&mut service, vec![AutomationTrigger::new("time", "daily")]);
        let now = crate::time::now_ms() as i64;
        healthy.next_run_at = now - 1;
        failing.next_run_at = now - 1;
        healthy.updated_at = now + 1;
        failing.updated_at = now;
        write_automation(service.db.conn(), &healthy).unwrap();
        write_automation(service.db.conn(), &failing).unwrap();
        service.db.conn().execute_batch(&format!(
            "CREATE TRIGGER reject_one_automation_run BEFORE INSERT ON automation_runs
             WHEN NEW.automation_id = '{}' BEGIN SELECT RAISE(ABORT, 'temporary write failure'); END;",
            failing.id
        )).unwrap();

        let (claimed, failure) = service.claim_due(now).unwrap();
        assert!(failure.unwrap().contains("temporary write failure"));
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].automation.id, healthy.id);
        assert_eq!(claimed[0].run.status, RunStatus::Pending);
        assert_eq!(
            get(service.db.conn(), &failing.id)
                .unwrap()
                .unwrap()
                .next_run_at,
            now - 1
        );
        assert!(service.runs(&failing.id).unwrap().is_empty());

        service
            .db
            .conn()
            .execute_batch("DROP TRIGGER reject_one_automation_run;")
            .unwrap();
        let (retried, failure) = service.claim_due(now).unwrap();
        assert_eq!(failure, None);
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].automation.id, failing.id);
        assert_eq!(service.runs(&healthy.id).unwrap().len(), 1);
    }

    #[test]
    fn missed_scheduled_occurrences_coalesce_to_the_latest_due_run() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        let mut automation = save(&mut service, vec![AutomationTrigger::new("time", "hourly")]);
        let start = local_at("2026-09-19T00:00:00");
        let now = local_at("2026-09-19T05:10:00");
        automation.next_run_at = start;
        write_automation(service.db.conn(), &automation).unwrap();

        let (claimed, failure) = service.claim_due(now).unwrap();
        assert_eq!(failure, None);
        assert_eq!(
            claimed.len(),
            1,
            "ten hours of sleep must dispatch only one latest run"
        );
        assert_eq!(claimed[0].run.status, RunStatus::Pending);
        assert_eq!(
            claimed[0].run.scheduled_for,
            local_at("2026-09-19T05:00:00")
        );
        assert_eq!(
            claimed[0].automation.next_run_at,
            local_at("2026-09-19T06:00:00")
        );

        let history = service.runs(&automation.id).unwrap();
        assert_eq!(history.len(), 6);
        assert_eq!(history[0].status, RunStatus::Pending);
        assert_eq!(
            history
                .iter()
                .filter(|r| r.status == RunStatus::Pending)
                .count(),
            1
        );
        assert_eq!(
            history
                .iter()
                .filter(|r| r.status == RunStatus::Skipped
                    && r.error.as_deref().is_some_and(|e| e.contains("Coalesced")))
                .count(),
            5
        );
    }

    #[test]
    fn one_corrupt_definition_or_run_row_does_not_fail_listing_or_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        let mut healthy = save(&mut service, vec![AutomationTrigger::new("time", "daily")]);
        let now = crate::time::now_ms() as i64;
        healthy.next_run_at = now - 1;
        write_automation(service.db.conn(), &healthy).unwrap();
        let pending = service.run_now(&healthy.id, now - 10).unwrap();

        service
            .db
            .conn()
            .execute(
                "INSERT INTO automations (id, definition_json, enabled, next_run_at, updated_at)
                 VALUES ('bad-auto', '{not-json', 1, 0, 0)",
                [],
            )
            .unwrap();
        service
            .db
            .conn()
            .execute(
                "INSERT INTO automation_runs (id, automation_id, created_at, status, run_json)
                 VALUES ('bad-run', ?1, ?2, 'pending', '{not-json')",
                params![healthy.id, now - 20],
            )
            .unwrap();

        let poll = service.poll(Some(now), now).unwrap();
        assert!(poll.failure.is_some());
        assert_eq!(poll.runs.len(), 2);
        assert!(poll.runs.iter().any(|d| d.run.id == pending.id));
        assert!(poll
            .runs
            .iter()
            .any(|d| d.automation.id == healthy.id && d.run.trigger == "scheduled"));
        assert_eq!(service.list().unwrap().len(), 1);
    }

    #[test]
    fn migrating_pre_p49_table_with_corrupt_run_json_does_not_fail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE automations (
               id TEXT PRIMARY KEY,
               definition_json TEXT NOT NULL,
               enabled INTEGER NOT NULL,
               next_run_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );
             CREATE TABLE automation_runs (
               id TEXT PRIMARY KEY,
               automation_id TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
               created_at INTEGER NOT NULL,
               run_json TEXT NOT NULL
             );",
        )
        .unwrap();
        let mut healthy = Automation::new("/repo".into(), "codex".into(), "model".into());
        healthy.name = "Healthy".into();
        healthy.prompt = "Check".into();
        healthy.triggers = vec![AutomationTrigger::new("time", "daily")];
        let now = crate::time::now_ms() as i64;
        healthy.next_run_at = now - 1;
        write_automation(&conn, &healthy).unwrap();
        conn.execute(
            "INSERT INTO automation_runs (id, automation_id, created_at, run_json)
             VALUES ('corrupt-legacy-run', ?1, ?2, '{not-json')",
            params![healthy.id, now - 20],
        )
        .unwrap();
        drop(conn);

        let mut service = Service::open(&path).unwrap();
        let poll = service.poll(Some(now), now).unwrap();
        assert_eq!(poll.runs.len(), 1);
        assert_eq!(poll.runs[0].automation.id, healthy.id);
    }

    #[test]
    fn prompt_copies_are_deduplicated_outside_run_json_and_cleaned_up_on_completion() {
        let directory = tempfile::tempdir().unwrap();
        let mut service = Service::open(&directory.path().join("sessions.sqlite")).unwrap();
        let mut draft = Automation::new("/repo".into(), "codex".into(), "model".into());
        draft.name = "Big prompt".into();
        draft.prompt = "A".repeat(4096);
        draft.triggers = vec![AutomationTrigger::new("time", "daily")];
        draft.sync_triggers(crate::time::now_ms() as i64);
        let saved = service.upsert(draft).unwrap();

        let now = crate::time::now_ms() as i64;
        let run1 = service.run_now(&saved.id, now).unwrap();
        let run2 = service.run_now(&saved.id, now + 1).unwrap();

        let prompt_rows: i64 = service
            .db
            .conn()
            .query_row("SELECT COUNT(*) FROM automation_prompts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(prompt_rows, 1, "identical pending prompts share one row");

        let raw_json: String = service
            .db
            .conn()
            .query_row(
                "SELECT run_json FROM automation_runs WHERE id = ?1",
                [&run1.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw_json.len() < 512, "run_json must not embed the prompt");

        service
            .update_run(&run1.id, RunStatus::Succeeded, None, None, now + 2)
            .unwrap();
        let prompt_rows: i64 = service
            .db
            .conn()
            .query_row("SELECT COUNT(*) FROM automation_prompts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(prompt_rows, 1, "run2 is still pending");

        service
            .update_run(&run2.id, RunStatus::Succeeded, None, None, now + 3)
            .unwrap();
        let prompt_rows: i64 = service
            .db
            .conn()
            .query_row("SELECT COUNT(*) FROM automation_prompts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            prompt_rows, 0,
            "unreferenced prompt is pruned on completion"
        );
    }

    #[test]
    fn shared_store_connection_does_not_bump_mono_work_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.sqlite");
        let mut store = crate::store::Store::open(&path).unwrap();
        let session = store.create("codex", "/repo").unwrap();
        let before = store.mono_work_revision(session.id).unwrap();

        let mut draft = Automation::new("/repo".into(), "codex".into(), "model".into());
        draft.name = "Shared conn".into();
        draft.prompt = "Check repo".into();
        draft.triggers = vec![AutomationTrigger::new("time", "daily")];
        draft.sync_triggers(crate::time::now_ms() as i64);
        let saved = store.automations().unwrap().upsert(draft).unwrap();
        store
            .automations()
            .unwrap()
            .run_now(&saved.id, crate::time::now_ms() as i64)
            .unwrap();

        let after = store.mono_work_revision(session.id).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn legacy_flat_trigger_json_hydrates_into_triggers_without_reemitting_legacy_fields() {
        let legacy = serde_json::json!({
            "id": "auto-legacy",
            "name": "Legacy",
            "prompt": "Check",
            "harness": "codex",
            "model": "",
            "cwd": "/repo",
            "workspaceMode": "worktree",
            "runtimeMode": "auto",
            "triggerKind": "time",
            "scheduleKind": "daily",
            "minute": 0,
            "time": "08:30",
            "dayOfWeek": 1,
            "missedRunGraceMinutes": 720,
            "enabled": true,
            "nextRunAt": 100
        });
        let automation: Automation = serde_json::from_value(legacy).unwrap();
        assert_eq!(automation.triggers.len(), 1);
        assert_eq!(automation.triggers[0].kind, "time");
        assert_eq!(automation.triggers[0].schedule_kind, "daily");
        assert_eq!(automation.triggers[0].time, "08:30");

        let encoded = serde_json::to_value(&automation).unwrap();
        assert!(encoded.get("triggerKind").is_none());
        assert!(encoded.get("scheduleKind").is_none());
        assert!(encoded.get("triggers").is_some());
    }
}
