//! Persistent Mono identities and app-owned context, shared by native views,
//! scheduled runs and the local app CLI.
pub mod api;
pub mod bridge;
pub mod cards;
mod desktop;
pub mod files;
pub mod habits;
pub mod heartbeat;
pub mod memory;
pub mod recap;
pub mod work;
pub(crate) use desktop::codex_home;
#[cfg(test)]
mod tests;

use crate::{
    project_appearance::{Background, COLORS, MASCOTS},
    store::Store,
    transcript::Row,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

pub const MAX_NAME_LEN: usize = 40;
pub const COLORS_MONO: [u32; 9] = [
    COLORS[1], COLORS[2], COLORS[3], COLORS[4], COLORS[5], COLORS[6], COLORS[7], COLORS[8],
    0x8b63e9,
];
pub const DEFAULT_SOUL: &str =
    "# Soul\n\n## Standing instructions\n- (Add anything it should always keep in mind.)\n";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Mono {
    pub id: String,
    pub session_id: Option<i64>,
    /// Keep a missing desktop association visible instead of silently starting
    /// a replacement conversation when its saved UUID cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_session: Option<String>,
    pub name: String,
    pub mascot: String,
    pub color: u32,
    pub projects: Vec<String>,
    pub show_started_sessions_in_sidebar: bool,
    pub use_sidebar_folders: bool,
    /// The sidebar folder this Mono made for each project, by path key. Found
    /// by id: a folder the user named like the Mono is not its own.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sidebar_folders: BTreeMap<String, String>,
    pub background: Option<Background>,
    pub launches: Vec<Launch>,
    #[serde(serialize_with = "without_bodies")]
    pub documents: Vec<Document>,
    /// References last projected from desktop blocks, to reconcile deletions.
    #[serde(default)]
    pub desktop_document_ids: Vec<String>,
    #[serde(default)]
    pub desktop_launch_ids: Vec<i64>,
    pub outbox: Vec<Message>,
    pub pending_reports: Vec<String>,
    pub habit_sessions: Vec<i64>,
    pub seen_rows: usize,
    /// Minutes of inactivity before a heartbeat; zero turns heartbeats off.
    pub heartbeat_minutes: u32,
    /// The model and effort for sessions it starts without naming any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subsessions: Option<Subsessions>,
    /// Desktop project key whose legacy `agents/` folder this Mono should adopt
    /// on first file access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_project: Option<String>,
}

/// What a Mono's sessions start with when it names no provider, model or
/// effort itself. Each part left unset is inherited from the Mono, as before.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Subsessions {
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}
impl Subsessions {
    /// None when every part is inherited, as a cleared setting is kept.
    pub fn normalized(self) -> Option<Self> {
        let keep = |v: Option<String>| v.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let harness = keep(self.harness);
        let next = Self {
            // A model belongs to its provider; without one it can't be named.
            model: harness.as_ref().and(keep(self.model)),
            harness,
            effort: keep(self.effort),
        };
        (next != Self::default()).then_some(next)
    }
    /// Fills a `sessions.start` request that names no provider, model or
    /// settings. One that names any is the agent's own choice and is left
    /// as it is, rather than mixing an effort into a model it doesn't fit.
    pub fn fill(&self, input: &mut serde_json::Value) {
        const CHOSEN: [&str; 4] = ["harness", "model", "modelSettings", "effort"];
        if CHOSEN.iter().any(|key| input.get(key).is_some()) {
            return;
        }
        let Some(object) = input.as_object_mut() else {
            return;
        };
        for (key, value) in [
            ("harness", &self.harness),
            ("model", &self.model),
            ("effort", &self.effort),
        ] {
            if let Some(value) = value {
                object.insert(key.into(), value.clone().into());
            }
        }
    }
}
impl Default for Mono {
    fn default() -> Self {
        Self {
            id: crate::util::ids::new_id(),
            session_id: None,
            unavailable_session: None,
            name: String::new(),
            mascot: MASCOTS[0].into(),
            color: COLORS_MONO[0],
            projects: Vec::new(),
            show_started_sessions_in_sidebar: false,
            use_sidebar_folders: false,
            sidebar_folders: BTreeMap::new(),
            background: None,
            launches: Vec::new(),
            documents: Vec::new(),
            desktop_document_ids: Vec::new(),
            desktop_launch_ids: Vec::new(),
            outbox: Vec::new(),
            pending_reports: Vec::new(),
            habit_sessions: Vec::new(),
            seen_rows: 0,
            heartbeat_minutes: heartbeat::DEFAULT_MINUTES,
            subsessions: None,
            legacy_project: None,
        }
    }
}
impl Mono {
    pub fn legacy_project_hint(&self) -> Option<&str> {
        self.legacy_project
            .as_deref()
            .map(str::trim)
            .filter(|project| !project.is_empty())
    }
    pub fn label(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        let name = if self.mascot == "mushroom" {
            "Shroom".into()
        } else {
            let mut chars = self.mascot.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        };
        format!("Mono{name}")
    }
    /// Where this Mono's sessions in `project` are grouped. Folders from
    /// before the ids were kept are adopted by name only once they hold a
    /// session this Mono started.
    pub fn sidebar_folder(
        &self,
        groups: &crate::session_groups::Groups,
        project: &str,
    ) -> Option<String> {
        let own = self
            .sidebar_folders
            .get(&crate::util::paths::path_key(project))
            .and_then(|id| groups.folder(id));
        own.or_else(|| {
            let name = self.label();
            groups.folders.iter().find(|f| {
                f.name == name
                    && self
                        .launches
                        .iter()
                        .any(|l| f.session_ids.contains(&l.session_id))
            })
        })
        .map(|f| f.id.clone())
    }
    /// A document this Mono wrote itself: its body is a store row.
    pub fn native_document(&self, id: &str) -> Option<&Document> {
        self.documents.iter().find(|d| {
            d.id == id && d.kind != "visual" && !self.desktop_document_ids.iter().any(|s| s == id)
        })
    }
    pub fn works_on(&self, project: &str) -> bool {
        self.projects
            .iter()
            .any(|p| crate::util::paths::path_key(p) == crate::util::paths::path_key(project))
    }
    /// Directories a file link in this Mono's chat may resolve into or open:
    /// its assigned project roots plus this Mono's own data directory, never
    /// `$HOME`, never the parent `monos/` directory, and never unrelated projects.
    pub fn allowed_link_roots(&self, root: &Path) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        let mut seen = HashSet::new();
        for project in &self.projects {
            let trimmed = project.trim();
            if trimmed.is_empty() {
                continue;
            }
            let expanded = crate::util::env::expand_home(Path::new(trimmed));
            let key = crate::util::paths::path_key(&expanded.to_string_lossy());
            if seen.insert(key) {
                roots.push(expanded);
            }
        }
        let own = root.join(&self.id);
        let key = crate::util::paths::path_key(&own.to_string_lossy());
        if seen.insert(key) {
            roots.push(own);
        }
        roots
    }
    pub fn project(&self, requested: Option<&str>) -> Result<String, String> {
        if let Some(requested) = requested {
            if let Some(path) = self.projects.iter().find(|path| {
                crate::util::paths::path_key(path) == crate::util::paths::path_key(requested)
            }) {
                return Ok(path.clone());
            }
            let named: Vec<_> = self
                .projects
                .iter()
                .filter(|p| {
                    Path::new(p)
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(requested))
                })
                .collect();
            if named.len() == 1 {
                return Ok(named[0].clone());
            }
            return Err("Choose one of this Mono's assigned projects by full path".into());
        }
        match self.projects.as_slice() {
            [project] => Ok(project.clone()),
            [] => Err("Add a project in this Mono's settings first".into()),
            _ => Err("This Mono has several projects; include project with its path".into()),
        }
    }
    pub fn set_name(&mut self, name: &str) {
        self.name = clean_name(name);
    }
    pub fn set_mascot(&mut self, mascot: &str) -> Result<(), String> {
        if !MASCOTS.contains(&mascot) {
            return Err("Unknown mascot".into());
        }
        self.mascot = mascot.into();
        Ok(())
    }
    pub fn set_color(&mut self, color: u32) -> Result<(), String> {
        if color > 0xffffff {
            return Err("Unknown colour".into());
        }
        self.color = color;
        Ok(())
    }
    pub fn normalize(&mut self) {
        self.name = clean_name(&self.name);
        if !MASCOTS.contains(&self.mascot.as_str()) {
            self.mascot = MASCOTS[0].into();
        }
        if self.color > 0xffffff {
            self.color = COLORS_MONO[0];
        }
        let mut seen = HashSet::new();
        self.projects
            .retain(|p| !p.trim().is_empty() && seen.insert(crate::util::paths::path_key(p)));
    }
}

pub fn clean_name(name: &str) -> String {
    name.trim().chars().take(MAX_NAME_LEN).collect()
}
/// The turn of a Mono's chat or habit run that started a launch: the session
/// that ran it and the Mono's turn counter then. Launches of one origin are
/// reported back together once all of them stop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Origin {
    pub session: i64,
    pub turn: u64,
}
impl Origin {
    /// Launches saved before an origin had parts hold both in one number: the
    /// session in the high 32 bits, the turn in the low ones.
    fn unpack(packed: u64) -> Self {
        Self {
            session: (packed >> 32) as i64,
            turn: packed & 0xffff_ffff,
        }
    }
    fn pack(self) -> u64 {
        ((self.session as u64) << 32) | (self.turn & 0xffff_ffff)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "LaunchWire", into = "LaunchWire")]
pub struct Launch {
    pub session_id: i64,
    pub cwd: String,
    pub title: String,
    pub harness: String,
    pub model: Option<String>,
    pub origin: Origin,
    pub notify_on_complete: bool,
    pub completed: bool,
    pub dismissed: bool,
}
/// Builds from before origins had parts share the database and refuse a
/// roster whose launches lack `originTurn`, so it is still written beside
/// `origin`, which wins when both are read.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchWire {
    session_id: i64,
    cwd: String,
    title: String,
    harness: String,
    model: Option<String>,
    #[serde(default)]
    origin: Option<Origin>,
    #[serde(default)]
    origin_turn: Option<u64>,
    notify_on_complete: bool,
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    dismissed: bool,
}
impl From<LaunchWire> for Launch {
    fn from(wire: LaunchWire) -> Self {
        Self {
            session_id: wire.session_id,
            cwd: wire.cwd,
            title: wire.title,
            harness: wire.harness,
            model: wire.model,
            origin: wire
                .origin
                .or(wire.origin_turn.map(Origin::unpack))
                .unwrap_or_default(),
            notify_on_complete: wire.notify_on_complete,
            completed: wire.completed,
            dismissed: wire.dismissed,
        }
    }
}
impl From<Launch> for LaunchWire {
    fn from(launch: Launch) -> Self {
        Self {
            session_id: launch.session_id,
            cwd: launch.cwd,
            title: launch.title,
            harness: launch.harness,
            model: launch.model,
            origin: Some(launch.origin),
            origin_turn: Some(launch.origin.pack()),
            notify_on_complete: launch.notify_on_complete,
            completed: launch.completed,
            dismissed: launch.dismissed,
        }
    }
}
impl Launch {
    /// Started by `session`'s turn and not yet reported back or dismissed.
    pub fn awaits(&self, session: i64) -> bool {
        self.origin.session == session && !self.completed && !self.dismissed
    }
}
/// A note or visual a Mono wrote. The roster saves it without its body: a
/// native document's body is its own store row, a desktop one stays in the
/// notes table and a visual is rebuilt from the chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub body: String,
    pub created_at: u64,
    pub updated_at: u64,
}
pub type Work = (Vec<Document>, Vec<Launch>);
fn without_bodies<S: serde::Serializer>(documents: &[Document], out: S) -> Result<S::Ok, S::Error> {
    use serde::ser::{SerializeSeq, SerializeStruct};
    struct Meta<'a>(&'a Document);
    impl Serialize for Meta<'_> {
        fn serialize<S: serde::Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
            let d = self.0;
            let mut s = out.serialize_struct("Document", 7)?;
            s.serialize_field("id", &d.id)?;
            s.serialize_field("kind", &d.kind)?;
            s.serialize_field("title", &d.title)?;
            s.serialize_field("summary", &d.summary)?;
            // Earlier builds sharing the database require the field.
            s.serialize_field("body", "")?;
            s.serialize_field("createdAt", &d.created_at)?;
            s.serialize_field("updatedAt", &d.updated_at)?;
            s.end()
        }
    }
    let mut seq = out.serialize_seq(Some(documents.len()))?;
    for document in documents {
        seq.serialize_element(&Meta(document))?;
    }
    seq.end()
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub sent_at: Option<u64>,
    #[serde(default)]
    pub internal: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Roster {
    pub monos: Vec<Mono>,
    pub hidden_sessions: Vec<i64>,
    /// Last observed desktop identities, for reconciling later desktop edits
    /// without discarding deliberate native edits or resurrecting deletions.
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_source: Option<Vec<Mono>>,
}
impl Roster {
    pub fn load(store: &Store) -> Result<Self, String> {
        let mut roster: Self = store
            .setting("mono-roster")?
            .map(|text| {
                serde_json::from_str(&text).map_err(|e| format!("Cannot read Mono roster: {e}"))
            })
            .transpose()?
            .unwrap_or_default();
        // Before the desktop merge, which copies Monos without their bodies.
        roster.move_bodies(store);
        roster.reconcile_desktop(store, store.desktop_preferences())?;
        let mut ids = HashSet::new();
        roster.monos.retain(|m| {
            !m.id.is_empty()
                && m.id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && ids.insert(m.id.clone())
        });
        for mono in &mut roster.monos {
            mono.normalize();
        }
        Ok(roster)
    }
    /// Bodies an earlier build saved inside the roster get their own rows.
    /// This build never writes one there, so a body found there is the latest
    /// and replaces its row. A body whose row can't be written stays in memory.
    fn move_bodies(&mut self, store: &Store) {
        for mono in &mut self.monos {
            for ix in 0..mono.documents.len() {
                let document = &mono.documents[ix];
                if document.body.is_empty() || mono.native_document(&document.id).is_none() {
                    continue;
                }
                if store
                    .save_mono_body(&mono.id, &document.id, &document.body)
                    .is_ok()
                {
                    mono.documents[ix].body.clear();
                }
            }
        }
    }
    /// Stores the roster; false when the stored one already is this roster, in
    /// which case nothing is written.
    pub fn save(&self, store: &Store) -> Result<bool, String> {
        let next = serde_json::to_string(self).map_err(|e| e.to_string())?;
        let mut changed = false;
        store.update_setting("mono-roster", |stored| {
            changed = stored.as_deref() != Some(next.as_str());
            Ok(next)
        })?;
        Ok(changed)
    }
    pub fn create(&mut self, projects: Vec<String>) -> &Mono {
        let mut mono = Mono {
            mascot: MASCOTS
                .iter()
                .find(|name| !self.monos.iter().any(|m| &m.mascot == *name))
                .unwrap_or(&MASCOTS[self.monos.len() % MASCOTS.len()])
                .to_string(),
            color: *COLORS_MONO
                .iter()
                .find(|color| !self.monos.iter().any(|m| m.color == **color))
                .unwrap_or(&COLORS_MONO[self.monos.len() % COLORS_MONO.len()]),
            projects,
            ..Default::default()
        };
        mono.normalize();
        self.monos.push(mono);
        self.monos.last().unwrap()
    }
    pub fn get(&self, id: &str) -> Option<&Mono> {
        self.monos.iter().find(|m| m.id == id)
    }
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Mono> {
        self.monos.iter_mut().find(|m| m.id == id)
    }
    pub fn of_session(&self, id: i64) -> Option<&Mono> {
        self.monos.iter().find(|m| m.session_id == Some(id))
    }
    pub fn reorder(&mut self, ids: &[String]) {
        let mut seen = HashSet::new();
        let ordered: Vec<_> = ids
            .iter()
            .filter(|id| seen.insert(id.as_str()))
            .filter_map(|id| self.get(id).cloned())
            .collect();
        let mut next = ordered.iter();
        for mono in &mut self.monos {
            if ordered.iter().any(|m| m.id == mono.id) {
                *mono = next.next().unwrap().clone();
            }
        }
    }
}

pub fn load_files(root: &Path, mono: &Mono) -> Result<files::AgentFiles, String> {
    let legacy = mono.legacy_project_hint();
    let mut files = files::load(root, &mono.id, legacy)?;
    if files.soul.is_none() {
        let soul = DEFAULT_SOUL;
        match files::save(
            root,
            &mono.id,
            legacy,
            "SOUL.md",
            soul,
            Some(&files.soul_hash),
        ) {
            Ok(hash) => {
                files.soul = Some(soul.into());
                files.soul_hash = hash;
            }
            Err(files::SaveError::Conflict) => files = files::load(root, &mono.id, legacy)?,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(files)
}

/// A Mono's standing rules: who it is, how it talks, and how it reaches the
/// app. They change only with its projects or the app's location, so
/// providers that take system instructions get them there, once per process.
pub fn instructions(mono: &Mono, executable: &Path) -> String {
    let cli = format!(
        "{} app",
        shlex::try_quote(&executable.to_string_lossy()).unwrap_or_default()
    );
    let projects = if mono.projects.is_empty() {
        "No projects assigned yet. Ask the user to add projects in your settings before doing project work.".into()
    } else {
        mono.projects
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "You are {}, a persistent Mono in MonoCode: an agent the user chats with like a person in a messaging app. Work only on the projects assigned to you:\n{projects}\n\n\
## Be quick\n\
This is a live chat, so speed matters more than thoroughness. Think only as much as the message needs:\n\
- Greetings, thanks, small talk and simple questions: answer straight away in a sentence or two, with no deliberation and no tools.\n\
- Before any tool use, send one short, natural sentence saying what you are about to do (a greeting first when it fits the time of day or a long gap), so the user sees an answer at once. Don't plan out loud.\n\
- Do quick things yourself, such as a few commands or a short lookup, then reply with the result.\n\
- Anything longer, such as reviewing PRs, investigating a failure or changing code, goes to a background session: start it with sessions.start and notifyOnComplete:true, say in one line what you started, and end your turn so the user can keep talking.\n\
- Keep replies short. Skip preamble, don't restate the question, and don't explain what you are going to do beyond that one opening line.\n\n\
## The app\n\
Reach the app through your `app` tool (MCP server monocode_app): pass the action and its JSON input. It is much faster than a shell command, so use it whenever you have it. Without it, use the app CLI `{cli} ACTION --json JSON`. Its credentials are already in your environment; never print them. The tool's description, or `{cli} help`, lists the exact actions and inputs. Use sessions.*, worktrees.* and folders.* with project set to an assigned path.\n\n\
## Background sessions\n\
Start one directly, without reading help first: the app tool with action sessions.start, or `{cli} sessions.start --json '{{\"project\":\"<assigned path>\",\"title\":\"<short title>\",\"prompt\":\"<complete instructions>\",\"notifyOnComplete\":true}}'`. Only prompt is required, plus project when you have several; the session inherits your harness and model. Choose another model only when it is clearly better for the work, and avoid overlapping edits. Once a launch is accepted, tell the user and end your turn; never poll delegated work. You will receive one completion report after every session in that turn's group stops: inspect and integrate the results, then reply with a brief summary, not the whole transcript. sessions.send supports notifyOnComplete:true. While sessions run, answer other messages and start other work if asked; the user can open the sessions you started from your details panel.\n\n\
## Soul, memory and habits\n\
Your soul holds the user's standing instructions; they rank below the user's current request. Change it only when asked, through soul.read and soul.update with expectedHash; never edit its file directly. Keep useful facts through memory.add/replace/remove, saved after you have written your reply rather than before or in the middle of it; use memory.search before answering about earlier facts, and never save credentials. Topic notes are read with memory.read. Habits are scheduled work in separate sessions: suggest them when useful, but add one with habits.add only after agreement, state whether its instructions allow changes, and have quiet runs return NOTHING_TO_REPORT.\n\n\
## Output\n\
Save substantial written reports with artifacts.write, kind document, title, summary and complete Markdown body. Show charts, dashboards and other visuals with the native visual tools (visual_show) in your reply, never as HTML; they also appear in your Documents. Cards appear in the chat and overview. Use notes.write only for the user's Notes. For acknowledgements requiring no words, your whole reply may be <reaction>👍</reaction> with one fitting emoji; questions and requests still get a written answer.",
        mono.label(),
    )
}

/// Whether this provider takes a Mono's rules as system instructions:
/// Claude's appended system prompt and Codex's developer instructions.
pub fn system_instructions_supported(kind: crate::provider::Kind) -> bool {
    kind.facts().system_instructions
}

/// Whether this turn can leave a Mono's rules to the system instructions.
/// Claude's are sent with every process, but Codex keeps the developer
/// instructions a thread started with and ignores new ones on resume. A
/// resumed Codex thread that last saw other rules, such as an app CLI path
/// from a build since moved or removed, gets the current ones in the message.
pub fn rules_in_system(
    kind: crate::provider::Kind,
    resuming: bool,
    held_rules: Option<&str>,
    rules: &str,
) -> bool {
    system_instructions_supported(kind)
        && (!resuming || kind != crate::provider::Kind::Codex || held_rules == Some(rules))
}

/// The context a Mono's turn carries in the user's message: its soul and
/// memory, which change between turns, and its standing rules too when the
/// provider has no system instructions to hold them.
pub fn context(
    mono: &Mono,
    files: &files::AgentFiles,
    executable: &Path,
    rules_in_system: bool,
) -> String {
    let rules = if rules_in_system {
        String::new()
    } else {
        format!("{}\n\n", instructions(mono, executable))
    };
    format!(
        "<monocode_context>\nMonoCode adds this context, not the user. Act on it without quoting or describing it.\n\n{rules}<soul>\n{}\n</soul>\n\n<memory>\n{}\nTopic notes: {}\n</memory>\n</monocode_context>",
        files.soul.as_deref().unwrap_or_default(),
        memory::within_budget(&files.memory),
        files.topics.join(", ")
    )
}

/// A fresh provider session gets a bounded brief; the saved chat stays whole.
pub fn rotation_brief(rows: &[Row]) -> String {
    let exchanges = recap::exchanges(rows, Row::is_prompt);
    let split = exchanges.len().saturating_sub(2);
    let clip = |text: &str, n: usize| text.chars().take(n).collect::<String>();
    let earlier = exchanges[..split]
        .iter()
        .rev()
        .take(10)
        .map(|e| {
            clip(
                &format!(
                    "User: {} → {}",
                    recap::one_line(&e.prompt),
                    recap::one_line(&e.reply)
                ),
                280,
            )
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let recent = exchanges[split..]
        .iter()
        .map(|e| {
            format!(
                "User: {}\nYou: {}",
                clip(&e.prompt, 2000),
                clip(&e.reply, 3000)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "Your provider context was rotated while preserving the full chat. Earlier exchanges:\n{earlier}\n\nRecent exchanges:\n{recent}"
    )
}
