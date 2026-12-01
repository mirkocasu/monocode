//! MonoCode Host v1 session sync. Values retain provider-specific block fields.
use super::Connections;
use crate::{agent::control, provider::Kind};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const HOST_PROTOCOL_VERSION: u64 = 1;

pub fn supported_providers() -> Vec<&'static str> {
    Kind::ALL.into_iter().map(|kind| kind.id()).collect()
}

/// The native common controls use the same provider-specific keys as the
/// headless host adapters. Other advertised controls retain their exact IDs.
pub fn wire_model_settings(
    provider: &str,
    settings: &crate::agent::Settings,
) -> HashMap<String, String> {
    let mut values = settings.model_settings.clone();
    if let Some(effort) = &settings.effort {
        values.insert(
            Kind::from_id(provider).facts().effort_key.into(),
            effort.clone(),
        );
    }
    if provider == "codex" {
        if let Some(tier) = &settings.service_tier {
            values.insert(control::SERVICE_TIER.into(), tier.clone());
        } else if settings.fast {
            values.insert(control::SERVICE_TIER.into(), "fast".into());
        }
    } else {
        values.insert(control::FAST.into(), settings.fast.to_string());
    }
    if let Some(thinking) = settings.thinking {
        values.insert(control::THINKING.into(), thinking.to_string());
    }
    values
}

/// The effort a host reports, read from the keys `wire_model_settings` writes.
/// Provider-specific controls such as OpenCode's variant are not the common effort.
pub fn wire_effort(kind: Kind, values: &HashMap<String, String>) -> Option<String> {
    std::iter::once(kind)
        .chain(Kind::ALL)
        .find_map(|kind| values.get(kind.facts().effort_key))
        .cloned()
}

/// Canonical configuration used to distinguish a local unsent choice from a
/// host update made by another desktop.
pub fn settings_configuration(provider: &str, settings: &crate::agent::Settings) -> Value {
    let model = settings.model.as_deref().map(|model| {
        if model.starts_with(&format!("{provider}:")) {
            model.to_owned()
        } else {
            format!("{provider}:{model}")
        }
    });
    json!({"model":model,"modelSettings":wire_model_settings(provider, settings),"runtimeMode":settings.access.id()})
}

/// Host attachment references require RFC 4122 UUIDs, unlike command IDs.
pub fn new_attachment_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
/// A transfer can exceed the per-response RPC cap while retaining a memory bound.
pub const MAX_SESSION_SYNC_UNITS: usize = 256 * 1024 * 1024;
const MAX_SESSION_SYNC_BYTES: usize = 512 * 1024 * 1024;
const MAX_SESSION_SYNC_CHUNKS: usize = 4096;

/// What a sync did to the snapshot a caller keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Synced {
    /// The host still has the revision the caller holds.
    Unchanged,
    /// The caller's snapshot was replaced or patched.
    Changed,
}

/// Applies `sync` to `known` in place. A delta applies only to its exact base
/// revision; callers recover from an error by loading a full snapshot. An
/// unchanged answer touches nothing, and a delta moves the blocks it keeps
/// instead of copying them, so a poll costs nothing like the whole session.
/// After an error `known` is not to be used.
pub fn merge_session_sync(known: &mut Option<Value>, mut sync: Value) -> Result<Synced, String> {
    match sync.get("kind").and_then(Value::as_str) {
        Some("snapshot") => {
            let value = sync
                .get_mut("value")
                .filter(|value| value.is_object())
                .map(Value::take)
                .ok_or("Invalid session snapshot")?;
            *known = Some(value);
            Ok(Synced::Changed)
        }
        Some(kind @ ("unchanged" | "delta")) => {
            let held = known.as_mut().ok_or("Session sync base does not match")?;
            let delta = kind == "delta";
            let base = sync
                .get(if delta { "base" } else { "revision" })
                .and_then(Value::as_u64);
            if base.is_none() || held.get("revision").and_then(Value::as_u64) != base {
                return Err("Session sync base does not match".into());
            }
            if !delta {
                return Ok(Synced::Unchanged);
            }
            let ids = sync
                .get("blockIds")
                .and_then(Value::as_array)
                .ok_or("Session sync is missing its block order")?;
            let changed = sync
                .get("blocks")
                .and_then(Value::as_array)
                .ok_or("Session sync is missing its blocks")?;
            if !sync.get("value").is_some_and(Value::is_object) {
                return Err("Session sync is missing its session".into());
            }
            let previous = held
                .pointer_mut("/session/blocks")
                .and_then(Value::as_array_mut)
                .ok_or("Session sync is missing its blocks")?;
            let id_of = |block: &Value| {
                block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or("Session sync has an invalid block")
            };
            let mut blocks = HashMap::new();
            for block in std::mem::take(previous) {
                blocks.insert(id_of(&block)?, block);
            }
            for block in changed {
                blocks.insert(id_of(block)?, block.clone());
            }
            let mut ordered: Vec<Value> = Vec::with_capacity(ids.len());
            let mut placed: HashMap<&str, usize> = HashMap::new();
            for id in ids {
                let id = id.as_str().ok_or("Session sync has an invalid block ID")?;
                let block = match placed.get(id) {
                    Some(at) => ordered[*at].clone(),
                    None => blocks.remove(id).ok_or("Session sync is missing a block")?,
                };
                placed.insert(id, ordered.len());
                ordered.push(block);
            }
            let mut next = sync["value"].take();
            next.get_mut("session")
                .and_then(Value::as_object_mut)
                .ok_or("Session sync is missing its session")?
                .insert("blocks".into(), Value::Array(ordered));
            *known = Some(next);
            Ok(Synced::Changed)
        }
        _ => Err("Invalid session sync response".into()),
    }
}

/// Fetches one immutable sync transfer. Offsets and the reported length count
/// UTF-16 units, as in the JavaScript host, rather than UTF-8 bytes or characters.
pub fn read_session_sync(
    session_id: &str,
    revision: Option<u64>,
    mut request: impl FnMut(&str, Value) -> Result<Value, String>,
) -> Result<Value, String> {
    let response = request(
        "sessions.sync",
        json!({ "sessionId": session_id, "revision": revision }),
    )?;
    if response.get("kind").and_then(Value::as_str) != Some("chunked") {
        return Ok(response);
    }
    let transfer = response
        .get("transfer")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("Invalid session transfer")?;
    let length = response
        .get("length")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|length| *length > 0 && *length <= MAX_SESSION_SYNC_UNITS)
        .ok_or("Session transfer has an invalid length")?;
    let mut offset = 0;
    let mut text = String::with_capacity(length.min(4 * 1024 * 1024));
    let mut chunks = 0;
    while offset < length {
        chunks += 1;
        if chunks > MAX_SESSION_SYNC_CHUNKS {
            return Err("Session transfer has too many pieces".into());
        }
        let chunk = request(
            "sessions.syncChunk",
            json!({
                "sessionId": session_id, "transfer": transfer, "offset": offset,
            }),
        )?;
        let data = chunk
            .get("data")
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty())
            .ok_or("Session transfer ended early")?;
        offset = offset
            .checked_add(data.encode_utf16().count())
            .ok_or("Session transfer has an unexpected length")?;
        if offset > length {
            return Err("Session transfer has an unexpected length".into());
        }
        if text.len().saturating_add(data.len()) > MAX_SESSION_SYNC_BYTES {
            return Err("Session transfer is too large".into());
        }
        text.push_str(data);
    }
    serde_json::from_str(&text).map_err(|_| "Invalid session transfer data".into())
}

impl Connections {
    /// The whole session, as the host has it now.
    pub fn load_session(&self, machine_id: &str, session_id: &str) -> Result<Value, String> {
        let mut snapshot = None;
        self.sync_session(machine_id, session_id, &mut snapshot)?;
        snapshot.ok_or_else(|| "Invalid session snapshot".into())
    }

    /// Brings `known` up to date with the host's session. A base the host can no
    /// longer patch from is replaced by a full snapshot; if that fails too,
    /// `known` is left empty so the next call starts clean.
    pub fn sync_session(
        &self,
        machine_id: &str,
        session_id: &str,
        known: &mut Option<Value>,
    ) -> Result<Synced, String> {
        let sync = |revision| {
            read_session_sync(session_id, revision, |method, params| {
                self.request(machine_id, method, params)
            })
        };
        let revision = known
            .as_ref()
            .and_then(|value| value.get("revision"))
            .and_then(Value::as_u64);
        match merge_session_sync(known, sync(revision)?) {
            Ok(synced) => Ok(synced),
            Err(_) => {
                *known = None;
                merge_session_sync(known, sync(None)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Value {
        json!({ "projectId": "project", "revision": 4, "status": "running", "updatedAt": 0,
            "session": { "id": "session", "busy": true, "blocks": [
                { "id": "user", "role": "user", "text": "Do it", "custom": true },
                { "id": "reply", "role": "assistant", "text": "Work", "streaming": true }
            ] }
        })
    }

    #[test]
    fn every_provider_is_offered_and_its_effort_survives_the_wire() {
        assert_eq!(supported_providers().len(), Kind::ALL.len());
        for kind in Kind::ALL {
            assert!(supported_providers().contains(&kind.id()));
            let settings = crate::agent::Settings {
                effort: Some("high".into()),
                ..Default::default()
            };
            let wire = wire_model_settings(kind.id(), &settings);
            assert_eq!(wire[kind.facts().effort_key], "high");
            assert_eq!(wire_effort(kind, &wire).as_deref(), Some("high"));
        }
        let variant = [("variant".to_owned(), "max".to_owned())].into();
        assert_eq!(wire_effort(Kind::OpenCode, &variant), None);
    }

    #[test]
    fn delta_keeps_unchanged_blocks_and_host_order() {
        let before = known();
        let mut held = Some(before.clone());
        let sync = json!({ "kind": "delta", "base": 4,
            "value": { "revision": 6, "status": "idle", "session": { "id": "session", "busy": false } },
            "blockIds": ["user", "reply", "done"],
            "blocks": [ { "id": "reply", "role": "assistant", "text": "Work done" },
                { "id": "done", "role": "system", "text": "Finished" } ]
        });
        assert_eq!(merge_session_sync(&mut held, sync), Ok(Synced::Changed));
        let next = held.unwrap();
        assert_eq!(next["revision"], 6);
        assert_eq!(next["session"]["busy"], false);
        assert_eq!(next["session"]["blocks"][0], before["session"]["blocks"][0]);
        assert_eq!(next["session"]["blocks"][1]["text"], "Work done");
        assert_eq!(next["session"]["blocks"][2]["id"], "done");
    }

    #[test]
    fn an_unchanged_answer_leaves_the_held_snapshot_alone() {
        let mut held = Some(known());
        assert_eq!(
            merge_session_sync(&mut held, json!({ "kind": "unchanged", "revision": 4 })),
            Ok(Synced::Unchanged)
        );
        assert_eq!(held, Some(known()));
    }

    #[test]
    fn a_delta_repeating_a_block_id_places_it_twice() {
        let mut held = Some(known());
        let sync = json!({ "kind": "delta", "base": 4,
            "value": { "revision": 5, "session": {} },
            "blockIds": ["user", "user"], "blocks": [] });
        assert_eq!(merge_session_sync(&mut held, sync), Ok(Synced::Changed));
        let blocks = held.unwrap()["session"]["blocks"].clone();
        assert_eq!(blocks[0], blocks[1]);
    }

    #[test]
    fn incompatible_deltas_and_unchanged_revisions_require_snapshot() {
        for (held, sync) in [
            (Some(known()), json!({ "kind": "unchanged", "revision": 3 })),
            (None, json!({ "kind": "unchanged", "revision": 4 })),
            (
                Some(known()),
                json!({ "kind": "delta", "base": 4,
                "value": { "revision": 5, "session": {} }, "blockIds": ["unknown"], "blocks": [] }),
            ),
        ] {
            let mut held = held;
            assert!(merge_session_sync(&mut held, sync).is_err());
        }
        let mut held = None;
        assert_eq!(
            merge_session_sync(&mut held, json!({ "kind": "snapshot", "value": known() })),
            Ok(Synced::Changed)
        );
        assert_eq!(held, Some(known()));
    }

    #[test]
    fn transfer_offsets_count_utf16_and_preserve_non_ascii() {
        let data = json!({ "kind": "snapshot", "value": { "text": "日本語 🖥 𝄞" } }).to_string();
        let pieces = [
            &data[..data.find('🖥').unwrap()],
            "🖥",
            &data[data.find('🖥').unwrap() + '🖥'.len_utf8()..],
        ];
        let mut index = 0;
        let mut units = 0;
        let sync = read_session_sync("session", Some(8), |method, params| {
            if method == "sessions.sync" {
                assert_eq!(params["revision"], 8);
                return Ok(json!({ "kind": "chunked", "transfer": "transfer", "length": data.encode_utf16().count() }));
            }
            assert_eq!(params["offset"], units);
            assert_eq!(params["transfer"], "transfer");
            let piece = pieces[index];
            units += piece.encode_utf16().count();
            index += 1;
            Ok(json!({ "data": piece }))
        }).unwrap();
        assert_eq!(sync["value"]["text"], "日本語 🖥 𝄞");
        assert_eq!(index, 3);
    }

    #[test]
    fn transfers_reject_empty_oversized_and_inconsistent_data() {
        for (length, data) in [
            (4_u64, ""),
            (1, "🖥"),
            (0, ""),
            (MAX_SESSION_SYNC_UNITS as u64 + 1, ""),
        ] {
            let mut called = 0;
            assert!(read_session_sync("session", None, |_, _| {
                called += 1;
                if called == 1 {
                    Ok(json!({ "kind": "chunked", "transfer": "t", "length": length }))
                } else {
                    Ok(json!({ "data": data }))
                }
            })
            .is_err());
        }
    }
}
