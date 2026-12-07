//! Where a session's queued messages and saved draft are kept: the queue column
//! and the draft block of the desktop schema, plus native-only recovery state in
//! the sidecar. A delivered message is recognised by the request id its prompt
//! block carries.
use super::{
    keys,
    shared::{blocks, encode, parse, sql},
    Store,
};
use crate::follow_up::{composer_messages_dir, Message, State};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

impl Store {
    pub fn follow_ups(&self, session: i64) -> Result<State, String> {
        if session < 0 {
            let mut state = self.recovery_state(session)?;
            state.paused = !state.messages.is_empty();
            return Ok(state);
        }
        let blocks = self.session_blocks(session)?;
        self.follow_ups_from_blocks(session, &blocks, None)
    }
    pub(super) fn follow_ups_from_blocks(
        &self,
        session: i64,
        blocks: &[Value],
        draft_at_hint: Option<(usize, &Value)>,
    ) -> Result<State, String> {
        let mut state = if session >= 0 {
            self.read_follow_ups_from_blocks(session, blocks, draft_at_hint)?
        } else {
            self.recovery_state(session)?
        };
        let ids: Vec<&str> = state
            .messages
            .iter()
            .chain(&state.draft)
            .map(|message| message.id.as_str())
            .collect();
        let delivered = self.delivered_messages_with_blocks(session, &ids, Some(blocks))?;
        state
            .messages
            .retain(|message| !delivered.contains(&message.id));
        if state
            .draft
            .as_ref()
            .is_some_and(|draft| delivered.contains(&draft.id))
        {
            state.draft = None;
        }
        // Recovery is always explicit: restored messages start paused.
        state.paused = !state.messages.is_empty();
        Ok(state)
    }
    pub fn save_follow_ups(&self, session: i64, state: &State) -> Result<(), String> {
        if session >= 0 {
            return self.write_follow_ups(session, state);
        }
        if self.recovery_state(session)?.revision > state.revision {
            return Ok(());
        }
        self.save_setting(&keys::follow_up(session), &encode(state)?)
    }
    /// The subset of `messages` whose prompt this session's history already
    /// records, anywhere in it and not only in its newest window.
    pub fn delivered_messages(
        &self,
        session: i64,
        messages: &[&str],
    ) -> Result<HashSet<String>, String> {
        self.delivered_messages_with_blocks(session, messages, None)
    }
    pub(super) fn delivered_messages_with_blocks(
        &self,
        session: i64,
        messages: &[&str],
        cached_blocks: Option<&[Value]>,
    ) -> Result<HashSet<String>, String> {
        // A remote transcript belongs to its host, which keeps its own receipts.
        if session < 0 || messages.is_empty() {
            return Ok(HashSet::new());
        }
        let original = self.persisted_session_id(session)?;
        if !self.is_indexed(&original)? {
            let wanted: HashSet<&str> = messages.iter().copied().collect();
            let owned_blocks;
            let blocks = match cached_blocks {
                Some(blocks) => blocks,
                None => {
                    owned_blocks = self.session_blocks(session)?;
                    &owned_blocks
                }
            };
            return Ok(blocks
                .iter()
                .filter_map(|block| block["appRequestId"].as_str())
                .filter(|id| wanted.contains(id))
                .map(str::to_owned)
                .collect());
        }
        let marks = vec!["?"; messages.len()].join(",");
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT DISTINCT json_extract(block_json,'$.appRequestId') FROM mono_blocks
             WHERE session_id=?1 AND is_user=1 AND json_extract(block_json,'$.appRequestId') IN ({marks})"
        )))?;
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&original];
        values.extend(messages.iter().map(|id| id as &dyn rusqlite::ToSql));
        let ids = sql(query.query_map(values.as_slice(), |row| row.get::<_, String>(0)))?;
        sql(ids.collect())
    }
    /// Stores the rows of a turn that began from a queued message and takes
    /// that message out of the queue, in one write, so a crash can never leave
    /// the prompt both recorded and still queued.
    pub fn deliver_follow_up(
        &self,
        session: i64,
        start: usize,
        rows: &[crate::transcript::Row],
        message_id: &str,
    ) -> Result<(), String> {
        if self.is_remote_id(session)? {
            return Err("Remote transcripts are owned by the host".into());
        }
        self.write_rows_with(session, start, rows, |next| {
            if let Some(prompt) = next
                .iter_mut()
                .rev()
                .find(|b| b["role"] == "user" && b["draft"] != true)
            {
                prompt["appRequestId"] = json!(message_id);
            }
            next.retain(|b| !(b["draft"] == true && b["id"].as_str() == Some(message_id)));
            let mut queued: Vec<Value> = parse(&self.stored_queue(session)?)?;
            queued.retain(|m| m["id"].as_str() != Some(message_id));
            let encoded = encode(&queued)?;
            self.patch_available(session, &[("queued_messages_json", json!(encoded))])?;
            self.remember_queue(session, encoded);
            Ok(())
        })
    }

    pub(super) fn recovery_state(&self, session: i64) -> Result<State, String> {
        Ok(self
            .setting(&keys::follow_up(session))?
            .map(|raw| parse(&raw))
            .transpose()?
            .unwrap_or_default())
    }
    fn read_follow_ups_from_blocks(
        &self,
        id: i64,
        blocks: &[Value],
        draft_at_hint: Option<(usize, &Value)>,
    ) -> Result<State, String> {
        let mut state = self.recovery_state(id)?;
        if self.has_column("queued_messages_json") {
            let raw = self.stored_queue(id)?;
            self.note_queue_read(id, &raw);
            state.messages = parse::<Vec<Value>>(&raw)?.iter().map(message).collect();
        }
        state.draft = None;
        if let Some((row_at, block)) = draft_at_hint {
            let mut draft = message(block);
            draft.at = row_at;
            state.draft = Some(draft);
        } else if let Some((at, block)) =
            blocks.iter().enumerate().find(|(_, b)| b["draft"] == true)
        {
            let mut draft = message(block);
            draft.at = blocks::project(&blocks[..at])?.len();
            state.draft = Some(draft);
        }
        Ok(state)
    }
    fn write_follow_ups(&self, id: i64, state: &State) -> Result<(), String> {
        self.writer()?;
        if self.recovery_state(id)?.revision > state.revision {
            return Ok(());
        }
        let manifests: HashMap<&str, Vec<Value>> = state
            .messages
            .iter()
            .chain(&state.draft)
            .map(|message| (message.id.as_str(), attachment_manifest(message)))
            .collect();
        let dropped = self.transaction(|| {
            let raw = self.stored_queue(id)?;
            self.check_queue(id, &raw)?;
            let old: Vec<Value> = parse(&raw)?;
            let messages = state
                .messages
                .iter()
                .map(|m| {
                    let mut value = old
                        .iter()
                        .find(|v| v["id"].as_str() == Some(&m.id))
                        .cloned()
                        .unwrap_or(json!({}));
                    update_message(&mut value, m, &manifests[m.id.as_str()]);
                    value
                })
                .collect::<Vec<_>>();
            let encoded = encode(&messages)?;
            // The sidecar state below keeps the queue where the schema has no column for it.
            self.patch_available(
                id,
                &[
                    ("queued_messages_json", json!(encoded)),
                    (
                        "queue_status",
                        json!(if state.paused { "paused" } else { "active" }),
                    ),
                ],
            )?;
            self.remember_queue(id, encoded);
            let mut blocks = self.current_blocks(id)?;
            let old_draft = blocks.iter().find(|b| b["draft"] == true).cloned();
            blocks.retain(|b| b["draft"] != true);
            let mut dropped = attachment_paths(old.iter().chain(&old_draft));
            if let Some(draft) = &state.draft {
                let mut value = old_draft
                    .filter(|v| v["id"].as_str() == Some(&draft.id))
                    .unwrap_or(json!({"id":draft.id,"role":"user","draft":true}));
                update_message(&mut value, draft, &manifests[draft.id.as_str()]);
                let mut at = blocks.len();
                let mut row = 0;
                for (ix, block) in blocks.iter().enumerate() {
                    if row >= draft.at {
                        at = ix;
                        break;
                    }
                    row += blocks::project(std::slice::from_ref(block))?.len();
                }
                blocks.insert(at, value);
            }
            self.store_blocks(id, &blocks)?;
            // A copy the transcript shows, or a message still keeps, stays.
            let kept = attachment_paths(messages.iter().chain(blocks.iter()));
            dropped.retain(|path| !kept.contains(path));
            Ok(dropped)
        })?;
        self.save_setting(&keys::follow_up(id), &encode(state)?)?;
        if let Some(data_dir) = self.data_dir() {
            remove_retained(&composer_messages_dir(data_dir, id), &dropped);
        }
        Ok(())
    }
}

fn message(value: &Value) -> Message {
    Message {
        id: value["id"].as_str().unwrap_or("").into(),
        text: value["text"].as_str().unwrap_or("").into(),
        prepared_prompt: value["preparedPrompt"].as_str().map(str::to_owned),
        attachments: value["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["path"].as_str())
            .map(PathBuf::from)
            .collect(),
        mode: value["intent"].as_str().map(str::to_owned),
        error: value["error"].as_str().map(str::to_owned),
        steer: value["steer"].as_bool().unwrap_or(false),
        deferred: value["deferred"].as_bool().unwrap_or(false),
        sent_at: value["sentAt"].as_u64(),
        ..Default::default()
    }
}

/// The attachment records a message gets when it first reaches the desktop schema.
fn attachment_manifest(message: &Message) -> Vec<Value> {
    message
        .attachments
        .iter()
        .map(|path| {
            json!({"id":path.to_string_lossy(),"path":path,
                "name":path.file_name().unwrap_or_default().to_string_lossy(),
                "mimeType":"application/octet-stream","kind":"file",
                "size":std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)})
        })
        .collect()
}

fn update_message(value: &mut Value, message: &Message, manifest: &[Value]) {
    value["id"] = json!(message.id);
    value["text"] = json!(message.text);
    value["preparedPrompt"] = json!(message.prepared_prompt);
    set_or_clear(
        value,
        "intent",
        message.mode.as_ref().map(|mode| json!(mode)),
    );
    set_or_clear(
        value,
        "error",
        message.error.as_ref().map(|error| json!(error)),
    );
    set_or_clear(value, "steer", message.steer.then(|| json!(true)));
    set_or_clear(value, "deferred", message.deferred.then(|| json!(true)));
    set_or_clear(value, "sentAt", message.sent_at.map(|at| json!(at)));
    if value["attachments"].is_null() {
        value["attachments"] = json!(manifest);
    }
}

/// Writes a field when the message has it and drops it otherwise, so a
/// cleared field is not left behind from an earlier save.
fn set_or_clear(value: &mut Value, field: &str, new: Option<Value>) {
    match new {
        Some(new) => value[field] = new,
        None => {
            if let Some(object) = value.as_object_mut() {
                object.remove(field);
            }
        }
    }
}

fn attachment_paths<'a>(items: impl Iterator<Item = &'a Value>) -> HashSet<PathBuf> {
    items
        .flat_map(|item| item["attachments"].as_array().into_iter().flatten())
        .filter_map(|attachment| attachment["path"].as_str())
        .map(PathBuf::from)
        .collect()
}

/// Deletes retained attachment copies under `root` and the folders they leave empty.
fn remove_retained(root: &Path, paths: &HashSet<PathBuf>) {
    for path in paths.iter().filter(|path| path.starts_with(root)) {
        if std::fs::remove_file(path).is_err() {
            continue;
        }
        let mut folder = path.parent();
        while let Some(dir) = folder.filter(|dir| *dir != root && dir.starts_with(root)) {
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            folder = dir.parent();
        }
    }
    let _ = std::fs::remove_dir(root);
}
