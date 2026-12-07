//! Shared project actions for ordinary Operator threads and resident Monos.
//! Visibility and Mono-only capabilities belong to the caller, not launch JSON.
use crate::{
    agent::{control, AccessMode, Settings},
    catalog::{Model, ModelControl},
    mono::api::Action,
    provider::Kind,
    store::Store,
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub mod ledger;
#[cfg(test)]
mod tests;

pub fn validate_operator(action: &str, input: &Value) -> Result<(), String> {
    if !Action::parse(action).is_some_and(|action| action.spec().operator) {
        return Err("Unknown Operator action. Run app help for project actions; memory, habits and artifacts require a Mono.".into());
    }
    crate::mono::api::validate(action, input)?;
    if input["notifyOnComplete"] == true {
        return Err("Completion notifications are only available in a Mono's chat".into());
    }
    Ok(())
}

/// What an Operator thread is told about the app CLI, ahead of its prompt.
pub fn operator_instructions(cli: &str) -> String {
    let actions = crate::mono::api::action_lines(|spec| spec.operator).join(", ");
    format!(
        "You have MonoCode app access for this project. Use the CLI: {cli} app ACTION --json JSON. Supported actions: {actions}. Scope is this thread's project. App credentials are in the environment; never print them. Respect the user’s request and selected access policy."
    )
}

pub fn text(input: &Value, key: &str, max: usize) -> Result<String, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= max)
        .map(|s| s.trim().to_owned())
        .ok_or_else(|| format!("Provide {key} (up to {max} bytes)."))
}
pub fn optional_text(input: &Value, key: &str, max: usize) -> Result<Option<String>, String> {
    input.get(key).map(|_| text(input, key, max)).transpose()
}
pub fn prompt(input: &Value) -> Result<String, String> {
    let prompt = text(input, "prompt", 240_000)?;
    if crate::composer::consume_command(&prompt, "operator").is_some() {
        return Err("App calls cannot enable /operator in another session".into());
    }
    Ok(prompt)
}
/// Advertise precisely the IDs and values accepted by launch_settings.
pub fn model_controls(kind: Kind, model: &Model) -> Vec<ModelControl> {
    let mut controls = model.controls.clone();
    if !model.efforts.is_empty() && !controls.iter().any(|c| control::is_effort(&c.id)) {
        controls.push(ModelControl {
            id: kind.facts().effort_key.into(),
            name: "Effort".into(),
            current: model.default_effort.clone().unwrap_or_default(),
            choices: model
                .efforts
                .iter()
                .map(|e| (e.clone(), e.clone()))
                .collect(),
        });
    }
    for (enabled, id, name) in [
        (model.fast, control::FAST, "Fast mode"),
        (model.thinking, control::THINKING, "Thinking"),
    ] {
        if enabled && !controls.iter().any(|c| c.id == id) {
            controls.push(ModelControl {
                id: id.into(),
                name: name.into(),
                current: "false".into(),
                choices: vec![("false".into(), "Off".into()), ("true".into(), "On".into())],
            });
        }
    }
    if !model.tiers.is_empty() && !controls.iter().any(|c| c.id == control::SERVICE_TIER) {
        controls.push(ModelControl {
            id: control::SERVICE_TIER.into(),
            name: "Service tier".into(),
            current: control::DEFAULT_TIER.into(),
            choices: std::iter::once((control::DEFAULT_TIER.into(), "Default".into()))
                .chain(model.tiers.clone())
                .collect(),
        });
    }
    controls
}
/// A model's effort levels as `sessions.start` accepts them, value and name.
pub fn effort_choices(kind: Kind, model: &Model) -> Vec<(String, String)> {
    model_controls(kind, model)
        .into_iter()
        .find(|c| control::is_effort(&c.id))
        .map(|c| c.choices)
        .unwrap_or_default()
}
pub fn model_description(kind: Kind, model: &Model) -> Value {
    json!({"id":model.id,"name":model.name,"settings":model_controls(kind,model).iter().map(|c| json!({"id":c.id,"label":c.name,"defaultValue":c.current,"options":c.choices.iter().map(|(value,label)|json!({"value":value,"label":label})).collect::<Vec<_>>()})).collect::<Vec<_>>()})
}

/// Cold catalog probes start a whole CLI each, so a few run at a time.
const PARALLEL_PROBES: usize = 3;

/// Discovery runs on workers, independently of which provider views are open.
pub fn models_catalog(profiles: Vec<(Kind, crate::accounts::Profile)>) -> Result<Value, String> {
    let describe = |(kind, profile): &(Kind, crate::accounts::Profile)| {
        let available = crate::provider::resolve(*kind).is_some();
        let result = if available {
            crate::catalog::models_for_blocking(*kind, profile)
        } else {
            Ok(Vec::new())
        };
        let (models, error) = match result {
            Ok(models) => (models, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        json!({"id":kind.id(),"available":available,"models":models.iter().map(|m|model_description(*kind,m)).collect::<Vec<_>>(),"error":error})
    };
    let harnesses = in_parallel(&profiles, PARALLEL_PROBES, describe)
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("Model discovery failed")?;
    let modes: Vec<_> = AccessMode::ALL
        .into_iter()
        .map(|mode| json!({"id":mode.id(),"label":mode.label(),"description":mode.description()}))
        .collect();
    Ok(json!({"harnesses":harnesses,"runtimeModes":modes}))
}

/// `work` over `items` on at most `workers` threads, in order. A job that
/// panicked is None.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new((0..items.len()).map(|_| None).collect::<Vec<_>>());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(item))).ok();
                results.lock().unwrap_or_else(|e| e.into_inner())[index] = result;
            });
        }
    });
    results.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// What a child session takes from the session that starts it: the model
/// choices and where it works. Every field is named, so a new `Settings` field
/// is inherited only by being added here.
fn inherited(caller: Settings) -> Settings {
    let Settings {
        account,
        usage_limit: _,
        revision,
        model,
        effort,
        access,
        fast,
        service_tier,
        thinking,
        model_settings,
        plan: _,
        operator: _,
        operator_enabled: _,
        orchestrator: _,
        orchestration_worker: _,
        new_worktree: _,
        worktree_base,
        worktree_cwd,
        worktree_removed: _,
        handoff: _,
        pending_provider_switch: _,
    } = caller;
    Settings {
        account,
        revision,
        model,
        effort,
        access,
        fast,
        service_tier,
        thinking,
        model_settings,
        worktree_base,
        worktree_cwd,
        ..Default::default()
    }
}

/// Account choice is supplied by the caller; transports and credentials are never
/// inherited from a Mono or an Operator grant into its child.
pub fn launch_settings(
    input: &Value,
    source_provider: &str,
    caller: Settings,
    kind: Kind,
    models: &[Model],
) -> Result<Settings, String> {
    let mut settings = inherited(caller);
    crate::mono::api::validate("sessions.start", input)?;
    let requested =
        optional_text(input, "model", 512)?.and_then(|m| crate::store::native_model(&m, kind.id()));
    let changing = source_provider != kind.id()
        || requested
            .as_ref()
            .is_some_and(|m| settings.model.as_ref() != Some(m));
    if changing {
        settings.model = None;
        settings.effort = None;
        settings.model_settings.clear();
        settings.fast = false;
        settings.thinking = None;
        settings.service_tier = None;
    }
    if let Some(model) = requested {
        settings.model = Some(model);
    }
    let selected = settings
        .model
        .as_deref()
        .and_then(|id| models.iter().find(|m| m.id == id))
        .or_else(|| models.iter().find(|m| m.default))
        .or_else(|| models.first());
    if input.get("model").is_some()
        && !models
            .iter()
            .any(|m| Some(m.id.as_str()) == settings.model.as_deref())
    {
        return Err("Unknown model; run models.list for exact model IDs".into());
    }
    if settings.model.is_none() {
        settings.model = selected.map(|m| m.id.clone());
    }
    let mut values: HashMap<String, String> = input
        .get("modelSettings")
        .map(|v| serde_json::from_value(v.clone()).map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or_default();
    if let Some(effort) = optional_text(input, "effort", 128)? {
        let model = selected.ok_or("No model settings available; run models.list first")?;
        let control = model_controls(kind, model)
            .into_iter()
            .find(|c| control::is_effort(&c.id))
            .ok_or("This model does not expose an effort setting")?;
        values.insert(control.id, effort);
    }
    if !values.is_empty() {
        let controls = model_controls(
            kind,
            selected.ok_or("No model settings available; run models.list first")?,
        );
        for (key, value) in &values {
            if !controls
                .iter()
                .any(|c| c.id == *key && c.choices.iter().any(|(id, _)| id == value))
            {
                return Err(format!(
                    "Invalid model setting {key}; run models.list for allowed values"
                ));
            }
            if control::is_effort(key) {
                settings.effort = Some(value.clone());
            }
            match key.as_str() {
                control::FAST | "fastMode" => settings.fast = value == "true",
                control::THINKING => settings.thinking = Some(value == "true"),
                control::SERVICE_TIER => {
                    settings.service_tier = (value != control::DEFAULT_TIER).then(|| value.clone())
                }
                _ => (),
            }
        }
        settings.model_settings.extend(values);
    }
    if let Some(mode) = input["runtimeMode"].as_str() {
        settings.access = AccessMode::from_id(mode);
    }
    let workspace = input["workspaceMode"].as_str().unwrap_or("current");
    if input.get("worktreeBase").is_some() && workspace != "worktree" {
        return Err("worktreeBase requires workspaceMode worktree".into());
    }
    if input.get("worktreeCwd").is_some() && workspace == "worktree" {
        return Err("worktreeCwd requires workspaceMode current".into());
    }
    if workspace == "worktree" {
        settings.worktree_cwd = None;
    }
    Ok(settings)
}

/// Runs on a worker. Only a listed, existing checkout may be selected.
pub fn launch_checkout(
    input: &Value,
    project: &str,
    session: i64,
    settings: &mut Settings,
) -> Result<(), String> {
    if let Some(cwd) = optional_text(input, "worktreeCwd", 4096)? {
        let snapshot = crate::git::snapshot(std::path::Path::new(project))?;
        let selected = snapshot
            .worktrees
            .into_iter()
            .find(|w| {
                !w.missing
                    && crate::util::paths::path_key(&w.path) == crate::util::paths::path_key(&cwd)
            })
            .ok_or("Worktree is unavailable in this project; run worktrees.list")?;
        settings.worktree_cwd = (crate::util::paths::path_key(&selected.path)
            != crate::util::paths::path_key(project))
        .then_some(selected.path);
    } else if input["workspaceMode"] == "worktree" {
        settings.worktree_cwd = Some(
            crate::git::create_worktree(
                std::path::Path::new(project),
                input["worktreeBase"].as_str().unwrap_or("HEAD"),
                session,
            )?
            .to_string_lossy()
            .into_owned(),
        );
    }
    Ok(())
}

/// A `sessions.start` request, after its caller checked who may start it.
pub struct Start<'a> {
    pub input: &'a Value,
    pub prompt: &'a str,
    pub project: &'a str,
    pub kind: Kind,
    /// The provider of the session that asks, whose settings `settings` are.
    pub source_provider: &'a str,
    pub settings: Settings,
    pub caller: i64,
    pub request: &'a str,
    pub fingerprint: &'a str,
    /// Remember `caller` as the session that started the new one.
    pub link_caller: bool,
}
pub struct Started {
    pub summary: crate::store::Session,
    pub settings: Settings,
    /// False when an earlier call with this request id already created it.
    pub fresh: bool,
}

/// Runs on a worker. Validates everything before the session exists, and
/// deletes it again if its checkout or configuration fails, so a rejected
/// request leaves nothing behind.
pub fn start_session(store: &std::sync::Mutex<Store>, request: Start) -> Result<Started, String> {
    let Start {
        input,
        prompt,
        project,
        kind,
        source_provider,
        settings,
        caller,
        request: request_id,
        fingerprint,
        link_caller,
    } = request;
    let lock = || {
        store
            .lock()
            .map_err(|_| "The store is unavailable".to_owned())
    };
    let wants_models = ["model", "modelSettings", "effort"]
        .iter()
        .any(|key| input.get(*key).is_some());
    let models = if wants_models {
        crate::catalog::models_for_blocking(kind, &settings.account)?
    } else {
        crate::catalog::cached_models_for(kind, &settings.account)
            .map(|models| models.to_vec())
            .unwrap_or_default()
    };
    let mut settings = launch_settings(input, source_provider, settings, kind, &models)?;
    settings.revision = 0;
    let title =
        optional_text(input, "title", 160)?.unwrap_or_else(|| prompt.chars().take(160).collect());
    let (mut summary, fresh) =
        lock()?.create_app_session(caller, request_id, fingerprint, kind.id(), project)?;
    if !fresh {
        if let Some(saved) = lock()?.agent_settings(summary.id)? {
            settings = saved;
        }
        summary.has_messages = true;
        return Ok(Started {
            summary,
            settings,
            fresh,
        });
    }
    let draft = input["draft"].as_bool().unwrap_or(false);
    let configure = |summary: &mut crate::store::Session, settings: &mut Settings| {
        // Worktree creation runs git, so the store is not held meanwhile.
        launch_checkout(input, project, summary.id, settings)?;
        let db = lock()?;
        db.title(summary.id, &title)?;
        summary.title = title.clone();
        db.configure_agent(summary.id, kind.id(), settings)?;
        if link_caller {
            db.save_started_link(summary.id, caller)?;
        }
        db.prepare_app_prompt(summary.id, request_id, prompt, draft)?;
        summary.has_messages = true;
        Ok::<_, String>(())
    };
    if let Err(error) = configure(&mut summary, &mut settings) {
        if settings.worktree_cwd.is_none() {
            let db = lock()?;
            let deleted = db.delete(summary.id);
            let _ = db.delete_settings(&[crate::store::keys::app_launch(caller, request_id)], None);
            drop(db);
            if let Ok(recordings) = deleted {
                recordings.forget();
            }
        }
        return Err(error);
    }
    Ok(Started {
        summary,
        settings,
        fresh,
    })
}

fn bounded(
    input: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    let value = input
        .get(key)
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| format!("{key} must be an integer"))
        })
        .transpose()?
        .unwrap_or(default as u64);
    if value < min as u64 || value > max as u64 {
        return Err(format!("{key} must be from {min} to {max}"));
    }
    Ok(value as usize)
}
fn capped(text: &str, max: usize) -> Value {
    let text = text.trim();
    json!({"text":text.chars().take(max).collect::<String>(),"truncated":text.chars().count()>max})
}
/// Prose-only exchanges, with canonical source block IDs as cursors.
pub fn conversation_page(blocks: &[Value], input: &Value) -> Result<Value, String> {
    let limit = bounded(input, "limit", 3, 1, 3)?;
    let max = bounded(input, "maxChars", 1200, 200, 6000)?;
    let mut turns: Vec<(&Value, Vec<&Value>)> = Vec::new();
    for block in blocks {
        if block["role"] == "user"
            && (block["internal"] != true || block["monoSessionCompletion"].is_object())
            && block["draft"] != true
        {
            turns.push((block, Vec::new()));
        } else if block["role"] == "assistant"
            && block["internal"] != true
            && block["text"].as_str().is_some_and(|s| !s.trim().is_empty())
        {
            if let Some((_, answers)) = turns.last_mut() {
                answers.push(block);
            }
        }
    }
    let end = match input.get("before") {
        Some(Value::String(before)) => turns
            .iter()
            .position(|(b, _)| b["id"] == *before)
            .ok_or("before is not a turn ID in this session")?,
        Some(value) => value
            .as_u64()
            .ok_or("before must be a turn ID")?
            .min(turns.len() as u64) as usize,
        None => turns.len(),
    };
    let start = end.saturating_sub(limit);
    let selected = &turns[start..end];
    Ok(json!({"turns":selected.iter().map(|(user,answers)|{
        let text=user["text"].as_str().unwrap_or("");
        let text=crate::composer::consume_command(text,"operator").unwrap_or(text);
        json!({"turnId":user["id"],"user":capped(text,max),"assistant":answers.last().map(|b|capped(b["text"].as_str().unwrap_or(""),max)),"earlierAssistantMessages":answers.len().saturating_sub(1)})
    }).collect::<Vec<_>>(),"nextBefore":if start>0 {selected.first().map(|(b,_)|b["id"].clone())}else{None}}))
}

/// Notes use their actual persisted string IDs, including desktop-created notes.
pub fn notes_action(
    store: &Store,
    caller: i64,
    request: &str,
    action: &str,
    input: &Value,
    projects: &[String],
) -> Result<Value, String> {
    let notes = store.list_notes()?;
    let allowed = |note: &crate::notes::Note| {
        note.source_cwd.as_deref().is_none_or(|cwd| {
            projects
                .iter()
                .any(|p| crate::util::paths::path_key(p) == crate::util::paths::path_key(cwd))
        })
    };
    let id = input
        .get("id")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_u64().map(|id| id.to_string()))
                .ok_or("id must be a note ID")
        })
        .transpose()?;
    if action == "notes.list" {
        let limit = bounded(input, "limit", 30, 1, 100)?;
        let offset = bounded(input, "offset", 0, 0, usize::MAX)?;
        let notes: Vec<_> = notes.iter().filter(|n| allowed(n)).collect();
        return Ok(
            json!({"total":notes.len(),"offset":offset,"notes":notes.iter().skip(offset).take(limit).map(|n|json!({"id":n.id,"title":n.title,"preview":n.preview(),"tags":n.tags,"sourceCwd":n.source_cwd})).collect::<Vec<_>>() }),
        );
    }
    let current = id
        .as_deref()
        .map(|id| {
            notes
                .iter()
                .find(|n| {
                    (n.id == id
                        || n.id == crate::response::Note::desktop_id(id)
                        || id
                            .parse::<u64>()
                            .is_ok_and(|number| crate::response::Note::names(&n.id, number)))
                        && allowed(n)
                })
                .ok_or("Note not found in this project")
        })
        .transpose()?;
    if action == "notes.read" {
        return current.map(|note| json!(note)).ok_or("Provide id".into());
    }
    let title = optional_text(input, "title", crate::notes::MAX_TITLE)?;
    let body = input
        .get("body")
        .map(|v| {
            v.as_str()
                .filter(|s| s.len() <= 240_000)
                .map(|s| s.replace("\r\n", "\n").replace('\r', "\n"))
                .ok_or("body must be text under 240000 bytes")
        })
        .transpose()?;
    let tags = input
        .get("tags")
        .map(|v| serde_json::from_value::<Vec<String>>(v.clone()).map_err(|e| e.to_string()))
        .transpose()?;
    if current.is_some() && title.is_none() && body.is_none() && tags.is_none() {
        return Err("Supply title, body or tags to update a note".into());
    }
    if current.is_none() && body.is_none() {
        return Err("body is required to create a note".into());
    }
    let body = body.unwrap_or_else(|| current.unwrap().body.clone());
    let id = current.map(|n| n.id.clone()).or(id).unwrap_or_else(|| {
        format!(
            "app-note-{caller}-{}",
            crate::util::ids::content_hash(request)
        )
    });
    let note = store.upsert_note(&crate::notes::NoteUpsert {
        id,
        title: title
            .or_else(|| current.map(|n| n.title.clone()))
            .unwrap_or_else(|| crate::notes::title(&body)),
        body,
        tags: tags
            .or_else(|| current.map(|n| n.tags.clone()))
            .unwrap_or_default(),
        source_session_id: match current {
            Some(note) => note.source_session_id.clone(),
            None => Some(store.persisted_session_id(caller)?),
        },
        source_cwd: current
            .map(|n| n.source_cwd.clone())
            .unwrap_or_else(|| projects.first().cloned()),
        finalize_slug: true,
    })?;
    Ok(json!(note))
}
