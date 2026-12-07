//! The app action table. Everything that names an action or its inputs reads
//! it from here: the validators of Operator threads and Monos, the read-only
//! rule, the help text, the Operator prompt, the transcript captions and both
//! dispatchers. Adding an action means adding one row.
use serde_json::Value;
use std::sync::OnceLock;

/// What one input field must look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Text,
    Flag,
    /// A non-negative whole number.
    Count,
    /// A text or numeric identifier.
    Id,
    /// A turn identifier, text or numeric.
    Turn,
    /// An object whose values are all text.
    Strings,
    /// Any JSON; the action reads it itself.
    Json,
}
impl Ty {
    fn check(self, key: &str, value: &Value) -> Result<(), String> {
        let valid = match self {
            Ty::Text => value.is_string(),
            Ty::Flag => value.is_boolean(),
            Ty::Count => value.as_u64().is_some(),
            // Remote sessions have negative desktop handles.
            Ty::Id if matches!(key, "sessionId" | "besideSessionId") => {
                value.is_string() || value.as_i64().is_some()
            }
            Ty::Id | Ty::Turn => value.is_string() || value.as_u64().is_some(),
            Ty::Strings => value
                .as_object()
                .is_some_and(|values| values.values().all(Value::is_string)),
            Ty::Json => true,
        };
        if valid {
            return Ok(());
        }
        Err(match self {
            Ty::Text => format!("{key} must be text"),
            Ty::Flag => format!("{key} must be true or false"),
            Ty::Count => format!("{key} must be a non-negative integer"),
            Ty::Id => format!("{key} must be an ID"),
            Ty::Turn => format!("{key} must be a turn ID"),
            Ty::Strings => format!("{key} must be an object of strings"),
            Ty::Json => unreachable!(),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub ty: Ty,
    pub required: bool,
    /// Shown after the name in the help, for a value with a fixed shape.
    pub hint: Option<&'static str>,
}
const fn req(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        required: true,
        hint: None,
    }
}
const fn opt(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        required: false,
        hint: None,
    }
}
const fn hint(field: Field, hint: &'static str) -> Field {
    Field {
        hint: Some(hint),
        ..field
    }
}

/// How the transcript names an action: what it is doing, what it did, and to what.
#[derive(Clone, Copy, Debug)]
pub struct Caption {
    pub doing: &'static str,
    pub done: &'static str,
    pub target: &'static str,
}
const fn caption(doing: &'static str, done: &'static str, target: &'static str) -> Caption {
    Caption {
        doing,
        done,
        target,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    ModelsList,
    SessionsList,
    SessionsRead,
    SessionsStart,
    SessionsSend,
    SessionsDraft,
    SessionsStop,
    SessionsArchive,
    SessionsDelete,
    WorktreesList,
    WorktreesCreate,
    FoldersList,
    FoldersMove,
    NotesList,
    NotesRead,
    NotesWrite,
    ArtifactsList,
    ArtifactsRead,
    ArtifactsWrite,
    SoulRead,
    SoulUpdate,
    MemoryRead,
    MemorySearch,
    MemoryAdd,
    MemoryReplace,
    MemoryRemove,
    HabitsList,
    HabitsAdd,
    HabitsUpdate,
    HabitsRun,
    HabitsRemove,
    ChatCard,
}

pub struct Spec {
    pub action: Action,
    pub name: &'static str,
    pub fields: &'static [Field],
    /// The help's input shape, when it can't be derived from the fields.
    pub shape: Option<&'static str>,
    /// Changes nothing, so it needs no receipt and a read-only thread may call it.
    pub read_only: bool,
    /// Whether an ordinary Operator thread may call it, not only a Mono.
    pub operator: bool,
    pub caption: Caption,
}

const PROJECT: Field = opt("project", Ty::Text);
const SESSION: Field = req("sessionId", Ty::Id);
const PAGE: [Field; 2] = [opt("limit", Ty::Count), opt("offset", Ty::Count)];
const CARD_SHAPE: &str = r#"{type:"pr",repo?,number,note?} / {type:"session",sessionId,note?} / {type:"choices",options:[text]} / {type:"habit",name,instructions,schedule}"#;
const SCHEDULE: &str = "{kind,time?,minute?,dayOfWeek?}";

const fn spec(
    action: Action,
    name: &'static str,
    fields: &'static [Field],
    read_only: bool,
    operator: bool,
    caption: Caption,
) -> Spec {
    Spec {
        action,
        name,
        fields,
        shape: None,
        read_only,
        operator,
        caption,
    }
}

const SESSIONS: Caption = caption("Checking", "Checked", "sessions");
const SESSION_UPDATE: Caption = caption("Updating", "Updated", "a session");
const PROJECT_WORK: Caption = caption("Organizing", "Organized", "the project");
const HABITS_UPDATE: Caption = caption("Updating", "Updated", "habits");
const MEMORY_CHECK: Caption = caption("Checking", "Checked", "memory");
const REMEMBER: Caption = caption("Remembering", "Remembered", "that");

/// In the order of [`Action`].
pub static ACTIONS: [Spec; 32] = [
    spec(
        Action::ModelsList,
        "models.list",
        &[],
        true,
        true,
        caption("Checking", "Checked", "models"),
    ),
    spec(
        Action::SessionsList,
        "sessions.list",
        &[PROJECT],
        true,
        true,
        SESSIONS,
    ),
    spec(
        Action::SessionsRead,
        "sessions.read",
        &[
            SESSION,
            PROJECT,
            opt("before", Ty::Turn),
            opt("limit", Ty::Count),
            opt("maxChars", Ty::Count),
        ],
        true,
        true,
        SESSIONS,
    ),
    spec(
        Action::SessionsStart,
        "sessions.start",
        &[
            req("prompt", Ty::Text),
            PROJECT,
            opt("harness", Ty::Text),
            opt("model", Ty::Text),
            opt("modelSettings", Ty::Strings),
            opt("effort", Ty::Text),
            opt("runtimeMode", Ty::Text),
            opt("title", Ty::Text),
            opt("draft", Ty::Flag),
            opt("reveal", Ty::Flag),
            opt("workspaceMode", Ty::Text),
            opt("worktreeBase", Ty::Text),
            opt("worktreeCwd", Ty::Text),
            opt("placement", Ty::Text),
            opt("besideSessionId", Ty::Id),
            opt("notifyOnComplete", Ty::Flag),
        ],
        false,
        true,
        caption("Starting", "Started", "a session"),
    ),
    spec(
        Action::SessionsSend,
        "sessions.send",
        &[
            SESSION,
            req("prompt", Ty::Text),
            PROJECT,
            opt("notifyOnComplete", Ty::Flag),
        ],
        false,
        true,
        caption("Messaging", "Messaged", "a session"),
    ),
    spec(
        Action::SessionsDraft,
        "sessions.draft",
        &[SESSION, req("prompt", Ty::Text), PROJECT],
        false,
        true,
        caption("Messaging", "Messaged", "a session"),
    ),
    spec(
        Action::SessionsStop,
        "sessions.stop",
        &[SESSION, PROJECT],
        false,
        true,
        SESSION_UPDATE,
    ),
    spec(
        Action::SessionsArchive,
        "sessions.archive",
        &[SESSION, PROJECT],
        false,
        true,
        SESSION_UPDATE,
    ),
    spec(
        Action::SessionsDelete,
        "sessions.delete",
        &[SESSION, PROJECT],
        false,
        true,
        SESSION_UPDATE,
    ),
    spec(
        Action::WorktreesList,
        "worktrees.list",
        &[PROJECT],
        true,
        true,
        PROJECT_WORK,
    ),
    spec(
        Action::WorktreesCreate,
        "worktrees.create",
        &[
            req("branch", Ty::Text),
            opt("base", Ty::Text),
            opt("existing", Ty::Flag),
            PROJECT,
        ],
        false,
        true,
        PROJECT_WORK,
    ),
    spec(
        Action::FoldersList,
        "folders.list",
        &[PROJECT],
        true,
        true,
        PROJECT_WORK,
    ),
    spec(
        Action::FoldersMove,
        "folders.move",
        &[
            SESSION,
            opt("folderId", Ty::Text),
            opt("newFolderName", Ty::Text),
            PROJECT,
        ],
        false,
        true,
        PROJECT_WORK,
    ),
    spec(
        Action::NotesList,
        "notes.list",
        &PAGE,
        true,
        true,
        caption("Reading", "Read", "notes"),
    ),
    spec(
        Action::NotesRead,
        "notes.read",
        &[req("id", Ty::Id)],
        true,
        true,
        caption("Reading", "Read", "notes"),
    ),
    spec(
        Action::NotesWrite,
        "notes.write",
        &[
            opt("id", Ty::Id),
            opt("title", Ty::Text),
            opt("body", Ty::Text),
            opt("tags", Ty::Json),
        ],
        false,
        true,
        caption("Writing", "Wrote", "a note"),
    ),
    spec(
        Action::ArtifactsList,
        "artifacts.list",
        &[opt("kind", Ty::Text), PAGE[0], PAGE[1]],
        true,
        false,
        caption("Reading", "Read", "documents"),
    ),
    spec(
        Action::ArtifactsRead,
        "artifacts.read",
        &[req("id", Ty::Id)],
        true,
        false,
        caption("Reading", "Read", "documents"),
    ),
    spec(
        Action::ArtifactsWrite,
        "artifacts.write",
        &[
            opt("id", Ty::Id),
            hint(req("kind", Ty::Text), "\"document\""),
            req("title", Ty::Text),
            req("body", Ty::Text),
            opt("summary", Ty::Text),
        ],
        false,
        false,
        caption("Writing", "Wrote", "a document"),
    ),
    spec(
        Action::SoulRead,
        "soul.read",
        &[],
        true,
        false,
        caption("Checking", "Checked", "instructions"),
    ),
    spec(
        Action::SoulUpdate,
        "soul.update",
        &[req("text", Ty::Text), req("expectedHash", Ty::Text)],
        false,
        false,
        caption("Updating", "Updated", "instructions"),
    ),
    spec(
        Action::MemoryRead,
        "memory.read",
        &[opt("topic", Ty::Text)],
        true,
        false,
        MEMORY_CHECK,
    ),
    spec(
        Action::MemorySearch,
        "memory.search",
        &[req("query", Ty::Text), opt("since", Ty::Text)],
        true,
        false,
        MEMORY_CHECK,
    ),
    spec(
        Action::MemoryAdd,
        "memory.add",
        &[
            req("fact", Ty::Text),
            opt("topic", Ty::Text),
            opt("until", Ty::Text),
        ],
        false,
        false,
        REMEMBER,
    ),
    spec(
        Action::MemoryReplace,
        "memory.replace",
        &[
            req("find", Ty::Text),
            req("fact", Ty::Text),
            opt("topic", Ty::Text),
            opt("until", Ty::Text),
        ],
        false,
        false,
        REMEMBER,
    ),
    spec(
        Action::MemoryRemove,
        "memory.remove",
        &[req("find", Ty::Text), opt("topic", Ty::Text)],
        false,
        false,
        REMEMBER,
    ),
    spec(
        Action::HabitsList,
        "habits.list",
        &[],
        true,
        false,
        caption("Checking", "Checked", "habits"),
    ),
    spec(
        Action::HabitsAdd,
        "habits.add",
        &[
            req("name", Ty::Text),
            req("instructions", Ty::Text),
            hint(req("schedule", Ty::Json), SCHEDULE),
        ],
        false,
        false,
        HABITS_UPDATE,
    ),
    spec(
        Action::HabitsUpdate,
        "habits.update",
        &[
            req("id", Ty::Id),
            opt("name", Ty::Text),
            opt("instructions", Ty::Text),
            opt("schedule", Ty::Json),
            opt("enabled", Ty::Flag),
        ],
        false,
        false,
        HABITS_UPDATE,
    ),
    spec(
        Action::HabitsRun,
        "habits.run",
        &[req("id", Ty::Id)],
        false,
        false,
        caption("Running", "Ran", "a habit"),
    ),
    spec(
        Action::HabitsRemove,
        "habits.remove",
        &[req("id", Ty::Id)],
        false,
        false,
        HABITS_UPDATE,
    ),
    Spec {
        shape: Some(CARD_SHAPE),
        ..spec(
            Action::ChatCard,
            "chat.card",
            &[
                opt("type", Ty::Text),
                opt("repo", Ty::Text),
                opt("number", Ty::Count),
                opt("note", Ty::Text),
                opt("sessionId", Ty::Id),
                opt("options", Ty::Json),
                opt("name", Ty::Text),
                opt("instructions", Ty::Text),
                opt("schedule", Ty::Json),
            ],
            false,
            false,
            caption("Preparing", "Prepared", "a card"),
        )
    },
];

impl Action {
    pub fn parse(name: &str) -> Option<Self> {
        ACTIONS.iter().find(|s| s.name == name).map(|s| s.action)
    }
    pub fn spec(self) -> &'static Spec {
        &ACTIONS[self as usize]
    }
    pub fn name(self) -> &'static str {
        self.spec().name
    }
    pub fn read_only(self) -> bool {
        self.spec().read_only
    }
}

/// Whether `action` changes nothing. Unknown names count as changing.
pub fn read_only(action: &str) -> bool {
    Action::parse(action).is_some_and(Action::read_only)
}

impl Spec {
    /// Whether the action works inside one of a Mono's assigned projects.
    pub fn takes_project(&self) -> bool {
        self.fields.iter().any(|f| f.name == "project")
    }
    /// `{prompt,project?,...}`, the way the help shows the input.
    pub fn shape(&self) -> String {
        if let Some(shape) = self.shape {
            return shape.to_owned();
        }
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|f| {
                format!(
                    "{}{}{}",
                    f.name,
                    f.hint.map(|h| format!(":{h}")).unwrap_or_default(),
                    if f.required { "" } else { "?" }
                )
            })
            .collect();
        format!("{{{}}}", fields.join(","))
    }
}

/// The action lines of the help: actions that take the same input share a line.
pub fn action_lines(only: impl Fn(&Spec) -> bool) -> Vec<String> {
    let mut lines: Vec<(Vec<&str>, String)> = Vec::new();
    for spec in ACTIONS.iter().filter(|s| only(s)) {
        let shape = spec.shape();
        match lines.last_mut() {
            Some((names, last)) if *last == shape => names.push(spec.name),
            _ => lines.push((vec![spec.name], shape)),
        }
    }
    lines
        .into_iter()
        .map(|(names, shape)| format!("{} {shape}", names.join(" / ")))
        .collect()
}

/// The app CLI's help, which is also the app tool's description.
pub fn help() -> &'static str {
    static HELP: OnceLock<String> = OnceLock::new();
    HELP.get_or_init(|| {
        format!(
            r#"MonoCode app access
Usage: monocode-gpui app ACTION --json '{{...}}' [--request-id ID]
Pass --input FILE or --input - to read a JSON object instead.
Actions:
{}
Ordinary Operator sessions are visible in project history. Mono launches follow its Show started sessions preference. reveal defaults to false and controls navigation, not history visibility. placement right/down explicitly opens a split beside besideSessionId (or the caller).
sessions.read returns up to three prose exchanges and nextBefore for older turns; pass that turn ID as before.
notes.write requires body for a new note; existing notes accept title, body or tags independently.
artifacts.list returns titles and summaries without bodies; artifacts.read returns one document whole.
Artifacts, memory, soul, habits, cards and notifyOnComplete:true require a Mono.
The CLI returns {{ok,result,requestId}}. Retry uncertain mutations with the same request ID and identical input.
Assigned projects alone may be addressed. Credentials are provided in the environment; never print them.
"#,
            action_lines(|_| true).join("\n")
        )
    })
}

/// Reject misspelled fields and ambiguous types before any app mutation.
pub fn validate(action: &str, input: &Value) -> Result<(), String> {
    let spec = Action::parse(action)
        .ok_or("Unknown app action. Run app help")?
        .spec();
    for (key, value) in input.as_object().ok_or("Input must be an object")? {
        let field = spec
            .fields
            .iter()
            .find(|f| f.name == key)
            .ok_or_else(|| format!("{action} does not take {key}"))?;
        field.ty.check(key, value)?;
    }
    if input["draft"] == true && input["notifyOnComplete"] == true {
        return Err("An unsent draft cannot send a completion notification".into());
    }
    if input.get("runtimeMode").is_some_and(|v| {
        v.as_str()
            .and_then(crate::agent::AccessMode::parse)
            .is_none()
    }) {
        return Err("Unknown runtimeMode".into());
    }
    if input
        .get("workspaceMode")
        .is_some_and(|v| !matches!(v.as_str(), Some("current" | "checkout" | "worktree")))
    {
        return Err("workspaceMode must be current, checkout or worktree".into());
    }
    if input
        .get("placement")
        .is_some_and(|v| !matches!(v.as_str(), Some("tab" | "right" | "down")))
    {
        return Err("placement must be tab, right or down".into());
    }
    if input.get("besideSessionId").is_some()
        && !matches!(input["placement"].as_str(), Some("right" | "down"))
    {
        return Err("besideSessionId requires placement right or down".into());
    }
    if input.get("tags").is_some_and(|v| {
        v.as_array().is_none_or(|a| {
            a.len() > crate::notes::MAX_TAGS
                || a.iter().any(|v| {
                    v.as_str()
                        .is_none_or(|s| s.len() > crate::notes::MAX_TAG_LENGTH)
                })
        })
    }) {
        return Err(format!(
            "tags must be an array of up to {} short strings",
            crate::notes::MAX_TAGS
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_before_mutation() {
        assert!(validate("sessions.start", &json!({"prompt":"x","draft":"false"})).is_err());
        assert!(validate("sessions.delete", &json!({"sessionId":1,"force":true})).is_err());
        assert!(validate("sessions.start", &json!({"runtimeMode":"unsafe"})).is_err());
        assert!(validate(
            "sessions.start",
            &json!({"prompt":"x","project":"/code","draft":true})
        )
        .is_ok());
    }

    #[test]
    fn the_table_is_indexed_by_its_actions_and_names_each_once() {
        for (index, spec) in ACTIONS.iter().enumerate() {
            assert_eq!(spec.action as usize, index, "{} is out of order", spec.name);
            assert_eq!(Action::parse(spec.name), Some(spec.action));
            assert_eq!(
                ACTIONS.iter().filter(|s| s.name == spec.name).count(),
                1,
                "{} is listed twice",
                spec.name
            );
            let mut fields: Vec<_> = spec.fields.iter().map(|f| f.name).collect();
            fields.sort_unstable();
            fields.dedup();
            assert_eq!(
                fields.len(),
                spec.fields.len(),
                "{} repeats a field",
                spec.name
            );
        }
        assert_eq!(Action::parse("sessions.explode"), None);
    }

    #[test]
    fn every_field_of_every_action_validates_with_a_value_of_its_type() {
        for spec in &ACTIONS {
            for field in spec.fields {
                let value = match (field.name, field.ty) {
                    ("runtimeMode", _) => json!("read-only"),
                    ("workspaceMode", _) => json!("current"),
                    ("placement", _) => json!("tab"),
                    (_, ty) => sample(ty),
                };
                let mut input = json!({});
                input[field.name] = value;
                let verdict = validate(spec.name, &input);
                // This field only combines with others.
                if field.name == "besideSessionId" {
                    continue;
                }
                assert!(verdict.is_ok(), "{} {}: {verdict:?}", spec.name, field.name);
                input[field.name] = json!({"wrong": null});
                if field.ty != Ty::Json {
                    assert!(
                        validate(spec.name, &input).is_err(),
                        "{} {}",
                        spec.name,
                        field.name
                    );
                }
            }
            assert!(validate(spec.name, &json!({"unlisted": true})).is_err());
        }
        assert!(validate("nothing.here", &json!({})).is_err());
    }

    fn sample(ty: Ty) -> Value {
        match ty {
            Ty::Text => json!("text"),
            Ty::Flag => json!(true),
            Ty::Count => json!(3),
            Ty::Id | Ty::Turn => json!("7"),
            Ty::Strings => json!({"key":"value"}),
            Ty::Json => json!(["a"]),
        }
    }

    #[test]
    fn help_lists_every_action_and_every_field() {
        let help = help();
        for spec in &ACTIONS {
            assert!(
                help.contains(spec.name),
                "{} is missing from the help",
                spec.name
            );
            if spec.shape.is_none() {
                for field in spec.fields {
                    assert!(
                        spec.shape().contains(field.name),
                        "{} {}",
                        spec.name,
                        field.name
                    );
                }
            }
        }
        for line in action_lines(|_| true) {
            assert!(help.contains(&line));
        }
        assert!(help
            .contains("sessions.stop / sessions.archive / sessions.delete {sessionId,project?}"));
        assert!(help.contains("sessions.send {sessionId,prompt,project?,notifyOnComplete?}"));
    }

    #[test]
    fn the_read_only_actions_are_those_that_change_nothing() {
        let names: Vec<_> = ACTIONS
            .iter()
            .filter(|s| s.read_only)
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            [
                "models.list",
                "sessions.list",
                "sessions.read",
                "worktrees.list",
                "folders.list",
                "notes.list",
                "notes.read",
                "artifacts.list",
                "artifacts.read",
                "soul.read",
                "memory.read",
                "memory.search",
                "habits.list",
            ]
        );
        assert!(read_only("notes.read"));
        assert!(!read_only("notes.write"));
        assert!(!read_only("unknown.action"));
    }

    #[test]
    fn session_ids_include_negative_remote_handles() {
        for input in [
            json!({"sessionId":-3720842865355117_i64}),
            json!({"sessionId":"-3720842865355117"}),
            json!({"sessionId":42}),
        ] {
            assert!(validate("sessions.read", &input).is_ok(), "{input}");
        }
        assert!(validate(
            "sessions.start",
            &json!({"prompt":"x","placement":"right","besideSessionId":-7})
        )
        .is_ok());
        assert!(validate("sessions.read", &json!({"sessionId":1.5})).is_err());
        assert!(validate("sessions.read", &json!({"sessionId":true})).is_err());
        assert!(validate("notes.read", &json!({"id":-1})).is_err());
    }
}
