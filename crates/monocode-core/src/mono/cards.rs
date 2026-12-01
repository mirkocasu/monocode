use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where a session a Mono started stands. Cards and the sessions panel show it
/// by this one vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchState {
    Working,
    Input,
    Draft,
    Failed,
    Stopped,
    Done,
    /// Its conversation is no longer in this window's store.
    Unavailable,
}
impl LaunchState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Input => "input",
            Self::Draft => "draft",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Done => "done",
            Self::Unavailable => "unavailable",
        }
    }
    /// The state a saved card names. Older builds wrote "Working" and
    /// "Saved"; the first still reads as working, anything unknown as done.
    pub fn parse(text: &str) -> Self {
        [
            Self::Working,
            Self::Input,
            Self::Draft,
            Self::Failed,
            Self::Stopped,
            Self::Unavailable,
        ]
        .into_iter()
        .find(|state| state.as_str().eq_ignore_ascii_case(text))
        .unwrap_or(Self::Done)
    }
    /// From what a session summary knows, without opening its provider.
    pub fn of_summary(needs_input: bool, busy: bool, has_messages: bool) -> Self {
        if needs_input {
            Self::Input
        } else if busy {
            Self::Working
        } else if !has_messages {
            Self::Draft
        } else {
            Self::Done
        }
    }
}

/// A card a Mono posts in its chat. Cards are stored in the transcript as this
/// JSON; the app fills in what the Mono can't know (a session's title and
/// state, a pull request's details).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Card {
    #[serde(rename_all = "camelCase")]
    Pr {
        #[serde(default)]
        id: String,
        number: u64,
        repo: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_draft: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        additions: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deletions: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Session {
        #[serde(default)]
        id: String,
        session_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<LaunchState>,
    },
    Choices {
        #[serde(default)]
        id: String,
        options: Vec<String>,
    },
    Habit {
        #[serde(default)]
        id: String,
        name: String,
        instructions: String,
        schedule: super::habits::Schedule,
    },
}
impl Card {
    pub fn set_id(&mut self, new: String) {
        let (Self::Pr { id, .. }
        | Self::Session { id, .. }
        | Self::Choices { id, .. }
        | Self::Habit { id, .. }) = self;
        *id = new;
    }
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
    /// Takes a pull request's details from `gh pr view --json` output.
    pub fn set_pull_request(&mut self, details: &Value) {
        if let Self::Pr {
            title,
            state,
            url,
            is_draft,
            additions,
            deletions,
            ..
        } = self
        {
            *title = details["title"].as_str().map(str::to_owned);
            *state = details["state"].as_str().map(str::to_owned);
            *url = details["url"].as_str().map(str::to_owned);
            *is_draft = details["isDraft"].as_bool();
            *additions = details["additions"].as_u64();
            *deletions = details["deletions"].as_u64();
        }
    }
}

fn text(v: &Value, key: &str, max: usize) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= max)
        .map(super::recap::one_line)
        .ok_or_else(|| format!("Provide {key} under {max} characters"))
}
pub fn parse(v: &Value) -> Result<Card, String> {
    let kind = v
        .get("type")
        .and_then(Value::as_str)
        .ok_or("Card type must be pr, session, choices or habit")?;
    let allowed = match kind {
        "pr" => vec!["repo", "number", "note"],
        "session" => vec!["sessionId", "note"],
        "choices" => vec!["options"],
        "habit" => vec!["name", "instructions", "schedule"],
        _ => return Err("Card type must be pr, session, choices or habit".into()),
    };
    if v.as_object()
        .ok_or("Provide a card object")?
        .keys()
        .any(|k| k != "type" && !allowed.contains(&k.as_str()))
    {
        return Err(format!("Unexpected {kind} card field"));
    }
    let note = v
        .get("note")
        .is_some()
        .then(|| text(v, "note", 280))
        .transpose()?;
    let id = String::new();
    Ok(match kind {
        "pr" => {
            let number = v
                .get("number")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .ok_or("Provide a positive PR number")?;
            let repo = v.get("repo").map(|_| text(v, "repo", 140)).transpose()?;
            if repo.as_ref().is_some_and(|r| {
                r.split('/').count() != 2
                    || !r
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
                    || r.starts_with('/')
                    || r.ends_with('/')
            }) {
                return Err("repo must be owner/name".into());
            }
            Card::Pr {
                id,
                number,
                repo,
                note,
                title: None,
                state: None,
                url: None,
                is_draft: None,
                additions: None,
                deletions: None,
            }
        }
        "session" => {
            let session_id = v
                .get("sessionId")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|n| *n > 0)
                .ok_or("Provide sessionId")?;
            Card::Session {
                id,
                session_id,
                note,
                title: None,
                state: None,
            }
        }
        "choices" => {
            let options = v
                .get("options")
                .and_then(Value::as_array)
                .filter(|o| !o.is_empty() && o.len() <= 4)
                .ok_or("Choose 1–4 replies")?;
            let options = options
                .iter()
                .map(|o| {
                    o.as_str()
                        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 160)
                        .map(str::to_owned)
                        .ok_or("Replies must contain 1–160 characters")
                })
                .collect::<Result<Vec<_>, _>>()?;
            Card::Choices { id, options }
        }
        "habit" => {
            let schedule: super::habits::Schedule =
                serde_json::from_value(v.get("schedule").cloned().ok_or("Provide schedule")?)
                    .map_err(|e| e.to_string())?;
            schedule.validate()?;
            Card::Habit {
                id,
                name: text(v, "name", super::habits::CARD_NAME_MAX)?,
                instructions: text(v, "instructions", super::habits::CARD_INSTRUCTIONS_MAX)?,
                schedule,
            }
        }
        _ => unreachable!(),
    })
}
pub fn pull_request(cwd: &str, repo: Option<&str>, number: u64) -> Result<Value, String> {
    let number = number.to_string();
    let mut args = vec![
        "pr",
        "view",
        &number,
        "--json",
        "title,state,url,isDraft,additions,deletions",
    ];
    if let Some(repo) = repo {
        args.extend(["--repo", repo]);
    }
    let output = crate::util::gh::gh(std::path::Path::new(cwd))
        .map_err(|_| "GitHub CLI not found")?
        .args(args)
        .run()
        .map_err(|error| error.chars().take(1000).collect::<String>())?;
    serde_json::from_str(&output).map_err(|e| e.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cards_validate_fields_and_do_not_accept_arbitrary_links_or_commands() {
        assert!(parse(&json!({"type":"pr","repo":"owner/repo;echo x","number":1})).is_err());
        assert!(parse(&json!({"type":"choices","options":["a"],"command":"rm"})).is_err());
        assert!(parse(&json!({"type":"choices","options":["a","b","c","d","e"]})).is_err());
        assert_eq!(
            parse(&json!({"type":"session","sessionId":"12"}))
                .unwrap()
                .to_value()["sessionId"],
            12
        );
        assert!(parse(&json!({"type":"habit","name":"Report","instructions":"Report builds","schedule":{"kind":"daily","time":"09:00"}})).is_ok());
    }

    #[test]
    fn a_card_keeps_the_shape_the_transcript_reads() {
        let mut card = parse(&json!({"type":"pr","repo":"o/r","number":7,"note":"Ready"})).unwrap();
        card.set_id("card-1".into());
        card.set_pull_request(&json!({"title":"Fix","state":"OPEN","url":"https://x","isDraft":false,"additions":3,"deletions":1}));
        assert_eq!(
            card.to_value(),
            json!({"type":"pr","id":"card-1","number":7,"repo":"o/r","note":"Ready","title":"Fix","state":"OPEN","url":"https://x","isDraft":false,"additions":3,"deletions":1})
        );
        let saved: Card = serde_json::from_value(card.to_value()).unwrap();
        assert_eq!(saved, card);
        let mut session = parse(&json!({"type":"session","sessionId":4})).unwrap();
        if let Card::Session { state, title, .. } = &mut session {
            *state = Some(LaunchState::Working);
            *title = Some("Review".into());
        }
        assert_eq!(session.to_value()["state"], "working");
    }

    #[test]
    fn one_state_vocabulary_round_trips_and_reads_old_cards_as_done() {
        for state in [
            LaunchState::Working,
            LaunchState::Input,
            LaunchState::Draft,
            LaunchState::Failed,
            LaunchState::Stopped,
            LaunchState::Done,
            LaunchState::Unavailable,
        ] {
            assert_eq!(LaunchState::parse(state.as_str()), state);
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
        assert_eq!(LaunchState::parse("Working"), LaunchState::Working);
        assert_eq!(LaunchState::parse("Saved"), LaunchState::Done);
        assert_eq!(
            LaunchState::of_summary(false, true, true),
            LaunchState::Working
        );
        assert_eq!(
            LaunchState::of_summary(false, false, false),
            LaunchState::Draft
        );
        assert_eq!(
            LaunchState::of_summary(true, true, true),
            LaunchState::Input
        );
    }
}
