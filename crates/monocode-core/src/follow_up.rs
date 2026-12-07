//! Durable composer messages. Delivery receipts live beside the transcript so a
//! crash between provider acceptance and the UI update cannot resend a message.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Where a session's queued and draft attachments are copied to, under the
/// database's folder. Deleting the session removes it whole.
pub(crate) fn composer_messages_dir(data_dir: &std::path::Path, session: i64) -> PathBuf {
    data_dir.join("composer-messages").join(session.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub id: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    /// Snapshot transport context without exposing it as the editable message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepared_prompt: Option<String>,
    pub attachments: Vec<PathBuf>,
    pub mode: Option<String>,
    /// Insertion point for a saved draft, independent of provider history.
    pub at: usize,
    pub error: Option<String>,
    pub steer: bool,
    /// A refused steer keeps its place even when later messages can steer.
    pub deferred: bool,
}
impl Message {
    pub fn label(&self) -> String {
        if self.text.trim().is_empty() {
            format!(
                "{} attachment{}",
                self.attachments.len(),
                if self.attachments.len() == 1 { "" } else { "s" }
            )
        } else {
            self.text.trim().to_owned()
        }
    }
    /// Editing ordinary text keeps snapshotted MCP context while its selected
    /// tokens remain present, including after restoring a saved queue.
    pub fn replace_text(&mut self, text: String, prepared: String) {
        let context = self
            .prepared_prompt
            .as_deref()
            .and_then(|prepared| prepared.strip_suffix(self.text.as_str()))
            .filter(|prefix| prefix.starts_with(crate::composer::MCP_CONTEXT))
            .map(str::to_owned);
        let tokens = |text: &str| {
            crate::composer::live_text(text)
                .split_whitespace()
                .map(|word| word.trim_matches(|c: char| "()[]{}.!?;,".contains(c)))
                .filter(|word| word.starts_with("@mcp/"))
                .map(str::to_owned)
                .collect::<std::collections::HashSet<_>>()
        };
        let previous = tokens(&self.text);
        self.prepared_prompt = if prepared != text {
            Some(prepared)
        } else if !previous.is_empty() && previous == tokens(&text) {
            context.map(|prefix| format!("{prefix}{text}"))
        } else {
            None
        };
        self.text = text;
    }
    pub fn can_steer(&self) -> bool {
        self.mode.is_none()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub revision: u64,
    pub messages: Vec<Message>,
    pub paused: bool,
    pub draft: Option<Message>,
}

impl State {
    /// Moves the queued message `id` to position `to`, returning whether the
    /// order changed.
    pub fn reorder(&mut self, id: &str, to: usize) -> bool {
        let Some(from) = self.messages.iter().position(|m| m.id == id) else {
            return false;
        };
        if to >= self.messages.len() || from == to {
            return false;
        }
        let message = self.messages.remove(from);
        self.messages.insert(to, message);
        true
    }
    /// Moves the queued message `id` by `delta` slots (`-1` up, `+1` down).
    pub fn move_by(&mut self, id: &str, delta: isize) -> bool {
        let Some(from) = self.messages.iter().position(|m| m.id == id) else {
            return false;
        };
        let Some(to) = from.checked_add_signed(delta) else {
            return false;
        };
        self.reorder(id, to)
    }
    /// Moves the queued message `id` to the head of the queue (next to send).
    pub fn move_to_front(&mut self, id: &str) -> bool {
        self.reorder(id, 0)
    }
    /// Snapshot picked files just once, as the desktop app persists queued
    /// attachment bytes. A later rename, edit or deletion of the original must
    /// not change the message the user already saved.
    pub fn retain_attachments(
        &mut self,
        session: i64,
        directory: Option<&std::path::Path>,
    ) -> Result<(), String> {
        let Some(directory) = directory else {
            return Ok(());
        };
        for message in self.messages.iter_mut().chain(self.draft.iter_mut()) {
            let root = composer_messages_dir(directory, session)
                .join(crate::util::ids::content_hash(&message.id));
            for source in &mut message.attachments {
                if source.starts_with(&root) {
                    continue;
                }
                let name = source.file_name().ok_or("An attachment has no file name")?;
                let slot = crate::util::ids::content_hash(&source.to_string_lossy());
                let parent = root.join(slot);
                let target = parent.join(name);
                if !target.exists() {
                    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
                    crate::util::fsx::copy_atomic(source, &target).map_err(|error| {
                        format!("Could not retain {}: {error}", source.display())
                    })?;
                }
                *source = target;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::Role;
    use crate::{store::Store, transcript::Transcript};
    #[test]
    fn prepared_context_is_durable_without_changing_the_visible_message() {
        let servers = ["\"docs\" (codex)".to_owned()];
        let mut message = Message {
            text: "Use @mcp/docs".into(),
            prepared_prompt: Some(crate::composer::with_mcp_context(&servers, "Use @mcp/docs")),
            ..Default::default()
        };
        let restored: Message =
            serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
        assert_eq!(restored.label(), "Use @mcp/docs");
        assert!(restored.prepared_prompt.is_some());
        message.replace_text(
            "Ask @mcp/docs instead".into(),
            "Ask @mcp/docs instead".into(),
        );
        assert_eq!(
            message.prepared_prompt,
            Some(crate::composer::with_mcp_context(
                &servers,
                "Ask @mcp/docs instead"
            ))
        );
        message.replace_text("Ask without a server".into(), "Ask without a server".into());
        assert!(message.prepared_prompt.is_none());
    }
    #[test]
    fn recovery_preserves_attachments_and_edits_but_never_replays_delivered_messages() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/tmp").unwrap();
        let message = Message {
            id: "first".into(),
            text: "edited 🙂".into(),
            attachments: vec!["/tmp/photo.png".into()],
            ..Default::default()
        };
        let mut state = State {
            revision: 2,
            messages: vec![message.clone()],
            draft: Some(Message {
                id: "draft".into(),
                text: "later".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        store.save_follow_ups(session.id, &state).unwrap();
        let recovered = store.follow_ups(session.id).unwrap();
        assert!(recovered.paused);
        assert_eq!(recovered.messages, vec![message]);
        state.revision = 1;
        state.messages.clear();
        store.save_follow_ups(session.id, &state).unwrap();
        assert_eq!(store.follow_ups(session.id).unwrap().messages.len(), 1);
        let mut transcript = Transcript::default();
        transcript.begin(Role::User);
        transcript.append("delivered");
        store
            .deliver_follow_up(session.id, 0, &transcript.rows, "first")
            .unwrap();
        assert!(store.follow_ups(session.id).unwrap().messages.is_empty());
        assert!(store.follow_ups(session.id).unwrap().draft.is_some());
    }

    #[test]
    fn retained_files_survive_original_edits_and_deletion_without_changing_their_names() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("design.txt");
        std::fs::write(&file, "original content").unwrap();
        let message = Message {
            id: "message".into(),
            attachments: vec![file.clone()],
            ..Default::default()
        };
        let mut state = State {
            messages: vec![message.clone()],
            ..Default::default()
        };
        let data = temp.path().join("data");
        state.retain_attachments(1, Some(&data)).unwrap();
        let retained = state.messages[0].attachments[0].clone();
        assert_eq!(retained.file_name(), file.file_name());
        std::fs::write(&file, "changed").unwrap();
        // A newer UI snapshot may still contain the original path.
        state.messages[0] = message;
        state.retain_attachments(1, Some(&data)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&retained).unwrap(),
            "original content"
        );
        std::fs::remove_file(&file).unwrap();
        state.retain_attachments(1, Some(&data)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&retained).unwrap(),
            "original content"
        );
    }

    #[test]
    fn removing_and_adding_attachments_retains_each_file_without_slot_collision() {
        let temp = tempfile::tempdir().unwrap();
        let dir_a = temp.path().join("a");
        let dir_b = temp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let first = dir_a.join("photo.png");
        let second = dir_b.join("photo.png");
        std::fs::write(&first, "first-bytes").unwrap();
        std::fs::write(&second, "second-bytes").unwrap();
        let data = temp.path().join("data");
        let mut state = State {
            messages: vec![Message {
                id: "m1".into(),
                attachments: vec![first, second.clone()],
                ..Default::default()
            }],
            ..Default::default()
        };
        state.retain_attachments(1, Some(&data)).unwrap();
        // Remove the first attachment, leaving the second, and add a new file with the same name.
        let dir_c = temp.path().join("c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let third = dir_c.join("photo.png");
        std::fs::write(&third, "third-bytes").unwrap();
        state.messages[0].attachments.remove(0);
        state.messages[0].attachments.push(third);
        state.retain_attachments(1, Some(&data)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&state.messages[0].attachments[0]).unwrap(),
            "second-bytes"
        );
        assert_eq!(
            std::fs::read_to_string(&state.messages[0].attachments[1]).unwrap(),
            "third-bytes"
        );
    }

    #[test]
    fn reorder_moves_messages_and_ignores_invalid_targets() {
        let msg = |id: &str| Message {
            id: id.into(),
            text: id.into(),
            ..Default::default()
        };
        let mut state = State {
            messages: vec![msg("a"), msg("b"), msg("c")],
            ..Default::default()
        };
        assert!(!state.move_by("a", -1));
        assert!(!state.move_by("c", 1));
        assert!(!state.reorder("missing", 0));
        assert!(!state.reorder("a", 0));
        assert!(state.move_by("c", -1));
        assert_eq!(
            state
                .messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "b"]
        );
        assert!(state.move_to_front("b"));
        assert_eq!(
            state
                .messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
    }
}
