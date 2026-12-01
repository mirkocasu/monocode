//! The React Mono habit schedule, claiming and run-history policy.
use super::files;
use chrono::{DateTime, Datelike, Duration, Local, Timelike};
use serde::{Deserialize, Serialize};
use std::path::Path;
pub const MAX: usize = 20;
/// Characters, for the name the user and the agent both type.
pub const NAME_MAX: usize = 120;
/// Bytes.
pub const INSTRUCTIONS_MAX: usize = 32_000;
/// A suggested habit shows its name and instructions in the chat card, so the
/// card asks for less; accepting the card creates the habit within the limits
/// above. Characters.
pub const CARD_NAME_MAX: usize = 80;
pub const CARD_INSTRUCTIONS_MAX: usize = 4_000;
const _: () = assert!(CARD_NAME_MAX <= NAME_MAX && CARD_INSTRUCTIONS_MAX * 4 <= INSTRUCTIONS_MAX);
const RUNS_MAX: usize = 20;
pub const GRACE_MS: u64 = 2 * 60 * 60 * 1000;
pub const TIMEOUT_MS: u64 = 60 * 60 * 1000;
pub const APPROVAL_WAIT_MS: u64 = 12 * 60 * 60 * 1000;
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    #[serde(alias = "kind")]
    pub schedule_kind: String,
    #[serde(default)]
    pub minute: u32,
    #[serde(default = "nine")]
    pub time: String,
    #[serde(default = "monday")]
    pub day_of_week: u32,
}
fn nine() -> String {
    "09:00".into()
}
fn monday() -> u32 {
    1
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            schedule_kind: "daily".into(),
            minute: 0,
            time: nine(),
            day_of_week: 1,
        }
    }
}
impl Schedule {
    pub fn validate(&self) -> Result<(), String> {
        let (h, m) = self.time.split_once(':').ok_or("Time must be HH:MM")?;
        if !["hourly", "daily", "weekdays", "weekly"].contains(&self.schedule_kind.as_str())
            || h.len() != 2
            || m.len() != 2
            || h.parse::<u32>().ok().is_none_or(|h| h > 23)
            || m.parse::<u32>().ok().is_none_or(|m| m > 59)
            || self.minute > 59
            || self.day_of_week > 6
        {
            return Err("Choose hourly, daily, weekdays or weekly, a valid 24-hour time, minute 0–59 and weekday 0–6".into());
        }
        Ok(())
    }
    pub fn label(&self) -> String {
        match self.schedule_kind.as_str() {
            "hourly" => format!("Hourly at :{:02}", self.minute),
            "weekdays" => format!("Weekdays at {}", self.time),
            "weekly" => format!(
                "{} at {}",
                [
                    "Sunday",
                    "Monday",
                    "Tuesday",
                    "Wednesday",
                    "Thursday",
                    "Friday",
                    "Saturday"
                ][self.day_of_week.min(6) as usize],
                self.time
            ),
            _ => format!("Daily at {}", self.time),
        }
    }
    pub fn next(&self, after: u64) -> Result<u64, String> {
        self.validate()?;
        let start = DateTime::from_timestamp_millis(after as i64)
            .ok_or("Invalid schedule date")?
            .with_timezone(&Local);
        let hour = self.time[..2].parse::<u32>().unwrap();
        let minute = self.time[3..].parse::<u32>().unwrap();
        // Iterate real minutes across DST transitions. Wall-clock predicates
        // avoid invalid or duplicated local-time arithmetic.
        let mut at =
            start.with_second(0).unwrap().with_nanosecond(0).unwrap() + Duration::minutes(1);
        for _ in 0..8 * 24 * 60 {
            let day = at.weekday().num_days_from_sunday();
            let matches = if self.schedule_kind == "hourly" {
                at.minute() == self.minute
            } else {
                at.hour() == hour
                    && at.minute() == minute
                    && match self.schedule_kind.as_str() {
                        "weekdays" => (1..=5).contains(&day),
                        "weekly" => day == self.day_of_week,
                        _ => true,
                    }
            };
            if matches {
                return Ok(at.timestamp_millis().max(0) as u64);
            }
            at += Duration::minutes(1);
        }
        Err("No next habit run found".into())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Habit {
    pub id: String,
    pub name: String,
    pub instructions: String,
    pub schedule: Schedule,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub next_run_at: u64,
    pub last_run_at: Option<u64>,
    #[serde(default, deserialize_with = "known_outcome")]
    pub last_outcome: Option<Outcome>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub runs: Vec<Run>,
    #[serde(default)]
    pub run_requested: bool,
    #[serde(default)]
    pub running_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_card: Option<String>,
}
fn yes() -> bool {
    true
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Posted,
    Quiet,
    Failed,
    Interrupted,
}
fn known_outcome<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Outcome>, D::Error> {
    let value = serde_json::Value::deserialize(value)?;
    Ok(serde_json::from_value(value).ok())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub at: u64,
    #[serde(default)]
    pub duration_ms: u64,
    pub outcome: Outcome,
    pub report: Option<String>,
    pub error: Option<String>,
}
impl Habit {
    pub fn new(
        name: String,
        instructions: String,
        schedule: Schedule,
        now: u64,
    ) -> Result<Self, String> {
        if name.trim().is_empty() || instructions.trim().is_empty() {
            return Err("A habit needs a name and instructions".into());
        }
        let name = valid_name(&name)?;
        let instructions = valid_instructions(&instructions)?.trim().into();
        let next_run_at = schedule.next(now)?;
        Ok(Self {
            id: crate::util::ids::new_id(),
            name,
            instructions,
            schedule,
            enabled: true,
            created_at: now,
            next_run_at,
            last_run_at: None,
            last_outcome: None,
            last_error: None,
            runs: Vec::new(),
            run_requested: false,
            running_since: None,
            from_card: None,
        })
    }
    pub fn due(&self, now: u64) -> bool {
        self.running_since.is_none()
            && (self.run_requested
                || self.enabled && self.next_run_at <= now && now - self.next_run_at <= GRACE_MS)
    }
    pub fn finish(&mut self, run: Run) {
        self.last_run_at = Some(run.at);
        self.last_outcome = Some(run.outcome);
        self.last_error = run.error.clone();
        self.running_since = None;
        self.runs.insert(0, run);
        self.runs.truncate(RUNS_MAX);
    }
}
/// The trimmed name, or why it cannot name a habit.
pub fn valid_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A habit needs a name".into());
    }
    if name.chars().count() > NAME_MAX {
        return Err(format!(
            "Habit name is too long (max {NAME_MAX} characters)"
        ));
    }
    Ok(name.into())
}
pub fn valid_instructions(instructions: &str) -> Result<&str, String> {
    if instructions.trim().is_empty() {
        return Err("A habit needs instructions".into());
    }
    if instructions.len() > INSTRUCTIONS_MAX {
        return Err(format!(
            "Habit instructions are too long (max {INSTRUCTIONS_MAX} bytes)"
        ));
    }
    Ok(instructions)
}
pub fn load(root: &Path, id: &str) -> Result<Vec<Habit>, String> {
    let file = files::read(root, id, None, "habits.json")?;
    Ok(parse(file.text.as_deref())?.habits)
}
/// habits.json as this app reads it. The desktop app shares the file and may
/// be newer, so entries this parser cannot read are carried through a rewrite
/// untouched instead of being dropped.
#[derive(Default)]
struct Parsed {
    habits: Vec<Habit>,
    /// Each unread entry, with the number of read habits before it.
    unread: Vec<(usize, serde_json::Value)>,
}
impl Parsed {
    fn values(&self, habits: &[Habit]) -> Result<Vec<serde_json::Value>, String> {
        let mut unread = self.unread.iter().peekable();
        let mut values = Vec::with_capacity(habits.len() + self.unread.len());
        for (index, habit) in habits.iter().enumerate() {
            while let Some((_, value)) = unread.next_if(|(before, _)| *before <= index) {
                values.push(value.clone());
            }
            values.push(serde_json::to_value(habit).map_err(|e| e.to_string())?);
        }
        values.extend(unread.map(|(_, value)| value.clone()));
        Ok(values)
    }
}
fn typed(mut value: serde_json::Value) -> Option<Habit> {
    // The desktop parser accepts each recent run independently. A bad
    // history item must not make the habit (and its controls) disappear.
    if let Some(items) = value.get_mut("runs") {
        let runs: Vec<Run> = items
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|run| serde_json::from_value::<Run>(run.clone()).ok())
            .take(RUNS_MAX)
            .collect();
        *items = serde_json::to_value(runs).ok()?;
    }
    serde_json::from_value::<Habit>(value).ok().filter(|h| {
        !h.id.trim().is_empty()
            && !h.name.trim().is_empty()
            && !h.instructions.trim().is_empty()
            && h.schedule.validate().is_ok()
    })
}
fn parse(text: Option<&str>) -> Result<Parsed, String> {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Ok(Parsed::default());
    };
    let source: Vec<serde_json::Value> =
        serde_json::from_str(text).map_err(|e| format!("Cannot read habits: {e}"))?;
    let mut parsed = Parsed::default();
    for value in &source {
        match typed(value.clone()).filter(|_| parsed.habits.len() < MAX) {
            Some(habit) => parsed.habits.push(habit),
            None => parsed.unread.push((parsed.habits.len(), value.clone())),
        }
    }
    Ok(parsed)
}
/// Applies `change` to the habits and saves them, unless it left the file's
/// content as it was: the scheduler calls this for every Mono on every tick.
pub fn update<T>(
    root: &Path,
    id: &str,
    change: impl Fn(&mut Vec<Habit>) -> Result<T, String>,
) -> Result<T, String> {
    for _ in 0..5 {
        let file = files::read(root, id, None, "habits.json")?;
        let parsed = parse(file.text.as_deref())?;
        let mut habits = parsed.habits.clone();
        let result = change(&mut habits)?;
        if habits.len() > MAX {
            return Err("At most 20 habits per Mono".into());
        }
        if parsed.values(&habits)? == parsed.values(&parsed.habits)? {
            return Ok(result);
        }
        let text = serde_json::to_string_pretty(&parsed.values(&habits)?)
            .map_err(|e| e.to_string())?
            + "\n";
        match files::save(root, id, None, "habits.json", &text, Some(&file.hash)) {
            Ok(_) => return Ok(result),
            Err(files::SaveError::Conflict) => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Habits kept changing; try again".into())
}
pub fn report(text: &str) -> Option<String> {
    let t = text.trim();
    let simple = t
        .chars()
        .filter(|c| !c.is_whitespace() && !"`*.".contains(*c))
        .collect::<String>();
    if simple == "NOTHING_TO_REPORT" {
        return None;
    }
    let text = t.trim_end_matches("NOTHING_TO_REPORT").trim();
    (!text.is_empty()).then(|| text.chars().take(4000).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_habit_optional_timestamps_and_partial_history_remain_editable() {
        let text = r#"[{"id":"desktop","name":"Digest","instructions":"Check the news",
            "schedule":{"scheduleKind":"daily"},"fromCard":"suggestion-1",
            "runs":[{"at":100,"outcome":"posted","report":"**News**"},
                    {"at":"bad","outcome":"failed"},
                    {"at":80,"outcome":"quiet"}]}]"#;
        let habits = parse(Some(text)).unwrap().habits;
        assert_eq!(habits.len(), 1);
        let h = &habits[0];
        assert_eq!(h.created_at, 0);
        assert_eq!(h.next_run_at, 0);
        assert_eq!(h.runs.len(), 2);
        assert_eq!(h.runs[0].duration_ms, 0);
        assert_eq!(h.runs[0].report.as_deref(), Some("**News**"));
        assert_eq!(h.from_card.as_deref(), Some("suggestion-1"));
        let serialized = serde_json::to_string(&habits).unwrap();
        assert_eq!(
            parse(Some(&serialized)).unwrap().habits[0].from_card,
            h.from_card
        );
    }

    fn temp_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("habits-{}", crate::util::ids::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn entries_this_parser_cannot_read_survive_a_rewrite_in_place() {
        let root = temp_root();
        let monthly = r#"{"id":"m","name":"Monthly","instructions":"Report","schedule":{"scheduleKind":"monthly"}}"#;
        let loose = r#"{"id":"l","name":"Loose","instructions":"Report","schedule":{"scheduleKind":"daily","time":"9:00"}}"#;
        let known = r#"{"id":"k","name":"Known","instructions":"Report","schedule":{"scheduleKind":"daily"}}"#;
        files::save(
            &root,
            "m",
            None,
            "habits.json",
            &format!("[{monthly},{known},{loose}]"),
            None,
        )
        .unwrap();
        assert_eq!(load(&root, "m").unwrap().len(), 1);
        update(&root, "m", |all| {
            all[0].enabled = false;
            all.push(Habit::new(
                "New".into(),
                "Report".into(),
                Schedule::default(),
                1,
            )?);
            Ok(())
        })
        .unwrap();
        let text = files::read(&root, "m", None, "habits.json")
            .unwrap()
            .text
            .unwrap();
        let saved: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        let ids: Vec<_> = saved
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["Monthly", "Known", "Loose", "New"]);
        assert_eq!(
            saved[0],
            serde_json::from_str::<serde_json::Value>(monthly).unwrap()
        );
        assert_eq!(
            saved[2],
            serde_json::from_str::<serde_json::Value>(loose).unwrap()
        );
        assert_eq!(saved[1]["enabled"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn habits_beyond_the_limit_stay_in_the_file() {
        let root = temp_root();
        let entries: Vec<_> = (0..MAX + 2)
            .map(|i| {
                serde_json::json!({"id":format!("h{i}"),"name":"Habit","instructions":"Report",
                    "schedule":{"scheduleKind":"daily"}})
            })
            .collect();
        let text = serde_json::to_string(&entries).unwrap();
        files::save(&root, "m", None, "habits.json", &text, None).unwrap();
        update(&root, "m", |all| {
            assert_eq!(all.len(), MAX);
            all[0].run_requested = true;
            Ok(())
        })
        .unwrap();
        let text = files::read(&root, "m", None, "habits.json")
            .unwrap()
            .text
            .unwrap();
        let saved: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved.len(), MAX + 2);
        assert_eq!(saved[MAX + 1]["id"], format!("h{}", MAX + 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_update_that_changes_nothing_writes_nothing() {
        let root = temp_root();
        update(&root, "m", |_| Ok(())).unwrap();
        let path = root.join("m").join("habits.json");
        assert!(!path.exists());
        let compact = r#"[{"id":"k","name":"Known","instructions":"Report","schedule":{"scheduleKind":"daily"}}]"#;
        files::save(&root, "m", None, "habits.json", compact, None).unwrap();
        update(&root, "m", |all| Ok(all.len())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), compact);
        update(&root, "m", |all| {
            all[0].run_requested = true;
            Ok(())
        })
        .unwrap();
        assert_ne!(std::fs::read_to_string(&path).unwrap(), compact);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_long_name_is_refused_for_its_length() {
        let name = "n".repeat(NAME_MAX + 1);
        let error = Habit::new(name, "Report".into(), Schedule::default(), 1).unwrap_err();
        assert!(error.contains("too long"), "{error}");
        assert!(error.contains(&NAME_MAX.to_string()), "{error}");
        assert!(Habit::new(
            "n".repeat(NAME_MAX),
            "Report".into(),
            Schedule::default(),
            1
        )
        .is_ok());
        assert!(
            Habit::new(" ".into(), "Report".into(), Schedule::default(), 1)
                .unwrap_err()
                .contains("needs a name")
        );
    }

    #[test]
    fn malformed_history_does_not_hide_an_otherwise_valid_habit() {
        let text = r#"[{"id":"desktop","name":"Digest","instructions":"Check updates",
            "schedule":{"scheduleKind":"hourly","minute":15},"runs":null}]"#;
        let habits = parse(Some(text)).unwrap().habits;
        assert_eq!(habits.len(), 1);
        assert!(habits[0].runs.is_empty());
    }
}
