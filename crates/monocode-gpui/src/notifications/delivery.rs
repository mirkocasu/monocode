//! Shared, side-effect-free notification delivery policy. The host owns OS
//! permission requests, dispatch, settings persistence, and opening sessions.

use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use monocode_core::util::{
    env,
    paths::{path_key, path_to_js},
};
use serde_json::{Value, json};

pub(crate) const CATEGORIES: [(&str, &str); 5] = [
    ("pullRequests", "Pull requests / Merge requests"),
    ("issues", "Issues and Linear tasks"),
    ("agentFinished", "Agent finished"),
    ("agentInput", "Agent approvals and questions"),
    ("reminders", "Reminders"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    Prompt,
    Granted,
    Denied,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Mute {
    #[default]
    None,
    Until(u64),
    Indefinite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotificationProject {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub kind: String,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProjectPreference {
    pub disabled: Vec<String>,
    pub mute: Mute,
    pub resumed_at: u64,
    pub enabled_after: HashMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProjectRule {
    pub enabled: bool,
    /// Last suppressed millisecond. A scheduled mute expires at its deadline.
    pub after: u64,
}

impl Default for ProjectRule {
    fn default() -> Self {
        Self {
            enabled: true,
            after: 0,
        }
    }
}

impl ProjectPreference {
    pub(crate) fn from_json(value: &Value) -> Self {
        let disabled = value["disabled"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let mute = match value.get("mutedUntil") {
            Some(Value::Null) => Mute::Indefinite,
            Some(raw) if raw.is_number() => Mute::Until(timestamp(raw)),
            _ => Mute::None,
        };
        let enabled_after = value["enabledAfter"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), timestamp(v)))
            .collect();
        Self {
            disabled,
            mute,
            resumed_at: timestamp(&value["resumedAt"]),
            enabled_after,
        }
    }

    pub(crate) fn is_muted(&self, now: u64) -> bool {
        match self.mute {
            Mute::Indefinite => true,
            Mute::Until(at) => at > now,
            Mute::None => false,
        }
    }

    pub(crate) fn muted_until(&self) -> Option<u64> {
        match self.mute {
            Mute::Until(at) => Some(at),
            _ => None,
        }
    }

    pub(crate) fn is_category_enabled(&self, category: &str) -> bool {
        !self.disabled.iter().any(|value| value == category)
    }

    pub(crate) fn rule(&self, category: &str) -> ProjectRule {
        let muted_after = match self.mute {
            Mute::Until(at) => at.saturating_sub(1),
            Mute::None | Mute::Indefinite => 0,
        };
        let enabled_after = self.enabled_after.get(category).copied().unwrap_or(0);
        ProjectRule {
            enabled: self.mute != Mute::Indefinite && self.is_category_enabled(category),
            after: self.resumed_at.max(muted_after).max(enabled_after),
        }
    }

    pub(crate) fn next_deadline(&self, now: u64) -> Option<u64> {
        if self.mute == Mute::Indefinite {
            return None;
        }
        let mute = match self.mute {
            Mute::Until(at) if at > now => Some(at),
            _ => None,
        };
        let resumed = (self.resumed_at > now).then(|| self.resumed_at.saturating_add(1));
        let enabled = self
            .enabled_after
            .values()
            .copied()
            .filter(|&at| at > now)
            .map(|at| at.saturating_add(1))
            .min();
        [mute, resumed, enabled].into_iter().flatten().min()
    }
}

impl ProjectRule {
    /// Read the shared preference schema, including indefinite null mutes.
    /// Invalid fields are ignored.
    pub fn from_preferences(preferences: &Value, project: &str, category: &str) -> Self {
        ProjectPreference::from_json(&preferences[project]).rule(category)
    }

    pub fn allows(self, occurred_at: u64, now: u64) -> bool {
        self.enabled && now > self.after && occurred_at > self.after
    }
}

fn home_key() -> &'static Option<String> {
    static HOME_KEY: OnceLock<Option<String>> = OnceLock::new();
    HOME_KEY.get_or_init(|| env::home().map(|home| path_key(&path_to_js(&home))))
}

pub(crate) fn looks_like_project(path: &str) -> bool {
    let key = path_key(path);
    !path.is_empty()
        && key != "/"
        && key != "~"
        && !(key.len() == 2 && key.ends_with(':'))
        && !path.contains(".app/")
        && !path.contains(".app\\")
        && home_key().as_ref().is_none_or(|home| home != &key)
}

pub(crate) fn parse_projects(value: &Value) -> Vec<NotificationProject> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let kind = p["kind"].as_str()?;
            if !["repository", "local", "linear", "jira"].contains(&kind) {
                return None;
            }
            let paths = p["paths"]
                .as_array()?
                .iter()
                .map(|entry| entry.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?;
            Some(NotificationProject {
                id: p["id"].as_str()?.to_owned(),
                name: p["name"].as_str()?.to_owned(),
                detail: p["detail"].as_str()?.to_owned(),
                kind: kind.to_owned(),
                paths,
            })
        })
        .collect()
}

pub(crate) fn known_project_id(projects: &Value, cwd: &str) -> Option<String> {
    if !looks_like_project(cwd) {
        return None;
    }
    let key = path_key(cwd);
    parse_projects(projects)
        .into_iter()
        .find(|project| project.paths.iter().any(|p| path_key(p) == key))
        .map(|project| project.id)
        .or_else(|| Some(format!("local:{key}")))
}

pub(crate) fn project_pref(rules: &Value, id: &str) -> ProjectPreference {
    ProjectPreference::from_json(&rules[id])
}

pub(crate) fn allows_project(
    rules: &Value,
    id: &str,
    category: &str,
    occurred_at: Option<u64>,
    now: u64,
) -> bool {
    ProjectRule::from_preferences(rules, id, category).allows(occurred_at.unwrap_or(now), now)
}

pub(crate) fn allows_path(
    rules: &Value,
    projects: &Value,
    cwd: &str,
    category: &str,
    occurred_at: Option<u64>,
    now: u64,
) -> bool {
    known_project_id(projects, cwd)
        .is_some_and(|id| allows_project(rules, &id, category, occurred_at, now))
}

pub(crate) fn is_path_muted(rules: &Value, projects: &Value, cwd: &str, now: u64) -> bool {
    known_project_id(projects, cwd).is_some_and(|id| project_pref(rules, &id).is_muted(now))
}

pub(crate) fn next_mute_deadline(rules: &Value, now: u64) -> Option<u64> {
    rules
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(|value| ProjectPreference::from_json(value).muted_until())
        .filter(|&at| at > now)
        .min()
}

pub(crate) fn next_rule_deadline(rules: &Value, now: u64) -> Option<u64> {
    rules
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(|value| ProjectPreference::from_json(value).next_deadline(now))
        .min()
}

pub(crate) fn mute_projects(rules: &mut Value, ids: &[String], mute: Option<Mute>, now: u64) {
    if !rules.is_object() {
        *rules = json!({});
    }
    for id in ids {
        let p = &mut rules[id];
        if !p.is_object() {
            *p = json!({"disabled": []});
        }
        match mute {
            Some(Mute::Indefinite) => p["mutedUntil"] = Value::Null,
            Some(Mute::Until(at)) => p["mutedUntil"] = json!(at),
            Some(Mute::None) | None => {
                if p.get("mutedUntil").is_some() {
                    if let Some(obj) = p.as_object_mut() {
                        obj.remove("mutedUntil");
                    }
                    p["resumedAt"] = json!(now);
                }
            }
        }
    }
}

pub(crate) fn mute_path(
    rules: &mut Value,
    projects: &Value,
    cwd: &str,
    mute: Option<Mute>,
    now: u64,
) {
    if let Some(id) = known_project_id(projects, cwd) {
        mute_projects(rules, &[id], mute, now);
    }
}

pub(crate) fn set_category(rules: &mut Value, id: &str, category: &str, enabled: bool, now: u64) {
    if !rules.is_object() {
        *rules = json!({});
    }
    let p = &mut rules[id];
    if !p.is_object() {
        *p = json!({"disabled": []});
    }
    let mut disabled: Vec<_> = p["disabled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| CATEGORIES.iter().any(|(cat, _)| id == cat))
        .map(str::to_owned)
        .collect();
    let was_disabled = disabled.iter().any(|id| id == category);
    disabled.retain(|id| id != category);
    if !enabled {
        disabled.push(category.to_owned());
    }
    if enabled && was_disabled {
        if !p["enabledAfter"].is_object() {
            p["enabledAfter"] = json!({});
        }
        p["enabledAfter"][category] = json!(now);
    }
    p["disabled"] = json!(disabled);
}

fn timestamp(value: &Value) -> u64 {
    value
        .as_f64()
        .filter(|number| number.is_finite() && *number >= 0.0)
        .map(|number| number.min(u64::MAX as f64) as u64)
        .unwrap_or(0)
}

pub fn should_notify(
    enabled: bool,
    permission: Permission,
    window_focused: bool,
    session_visible: bool,
) -> bool {
    enabled
        && !(window_focused && session_visible)
        && matches!(permission, Permission::Prompt | Permission::Granted)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Session(i64),
    /// Preserve the due timestamp when clearing: stale clicks must never clear a
    /// newer reminder. The host must clear with Some(due_at) before opening.
    Reminder {
        session_id: i64,
        due_at: u64,
    },
}

impl Target {
    /// Sequence prevents replacement of an earlier banner for this session.
    pub fn tag(self, sequence: u64) -> String {
        match self {
            Self::Session(id) => format!("monocode-session:{id}:{sequence}"),
            Self::Reminder { session_id, due_at } => {
                format!("monocode-reminder:{session_id}:{due_at}")
            }
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        if let Some(rest) = tag.strip_prefix("monocode-session:") {
            let (id, sequence) = rest.split_once(':')?;
            sequence.parse::<u64>().ok()?;
            return Some(Self::Session(id.parse().ok()?));
        }
        let (id, due) = tag.strip_prefix("monocode-reminder:")?.split_once(':')?;
        Some(Self::Reminder {
            session_id: id.parse().ok()?,
            due_at: due.parse().ok()?,
        })
    }
}

/// First nonempty paragraph with collapsed whitespace, capped at 240 UTF-16
/// code units (JavaScript's string length). Never split a Unicode scalar while
/// truncating.
pub fn clip_body(text: &str) -> String {
    let mut paragraph = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !paragraph.is_empty() {
                break;
            }
        } else {
            paragraph.extend(line.split_whitespace());
        }
    }
    let body = paragraph.join(" ");
    if body.encode_utf16().count() <= 240 {
        return body;
    }
    let mut used = 0;
    let mut clipped = String::new();
    for character in body.chars() {
        used += character.len_utf16();
        if used > 239 {
            break;
        }
        clipped.push(character);
    }
    clipped.push('…');
    clipped
}

/// Count sessions that need attention, never individual requests. One session
/// counts once whether it waits for input, finished unseen, or both. The badge
/// is independent of notification opt-in, project muting, and visible sessions.
pub fn dock_badge_count(sessions: impl IntoIterator<Item = (i64, bool)>) -> usize {
    sessions
        .into_iter()
        .filter_map(|(id, needs_attention)| needs_attention.then_some(id))
        .collect::<HashSet<_>>()
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_counts_sessions_once_and_skips_quiet_ones() {
        assert_eq!(dock_badge_count([(1, true), (1, true), (2, false)]), 1);
        assert_eq!(dock_badge_count([(1, false), (2, false)]), 0);
        assert_eq!(dock_badge_count([(1, true), (2, true)]), 2);
    }

    #[test]
    fn mute_boundaries_and_rule_allow_agree_and_schedule_next_deadline() {
        let now = 1_000_000;
        let deadline = now + 5_000;
        let id = "local:/work/repo".to_owned();
        let mut rules = json!({});

        mute_projects(
            &mut rules,
            std::slice::from_ref(&id),
            Some(Mute::Until(deadline)),
            now,
        );
        let pref = project_pref(&rules, &id);
        assert!(pref.is_muted(deadline - 1));
        assert!(!pref.rule("agentInput").allows(deadline - 1, deadline - 1));
        assert!(!pref.is_muted(deadline));
        assert!(pref.rule("agentInput").allows(deadline, deadline));
        assert_eq!(next_rule_deadline(&rules, now), Some(deadline));
        assert_eq!(next_rule_deadline(&rules, deadline), None);

        mute_projects(&mut rules, std::slice::from_ref(&id), None, deadline + 10);
        let resumed = project_pref(&rules, &id);
        assert!(!resumed.is_muted(deadline + 10));
        assert!(
            !resumed
                .rule("agentInput")
                .allows(deadline + 5, deadline + 20)
        );
        assert!(
            resumed
                .rule("agentInput")
                .allows(deadline + 11, deadline + 20)
        );

        mute_projects(
            &mut rules,
            std::slice::from_ref(&id),
            Some(Mute::Indefinite),
            deadline + 20,
        );
        let indefinite = project_pref(&rules, &id);
        assert!(indefinite.is_muted(u64::MAX - 1));
        assert!(
            !indefinite
                .rule("agentInput")
                .allows(u64::MAX - 1, u64::MAX - 1)
        );
        assert_eq!(next_rule_deadline(&rules, now), None);

        set_category(&mut rules, &id, "agentInput", false, now);
        assert!(!project_pref(&rules, &id).is_category_enabled("agentInput"));
        set_category(&mut rules, &id, "agentInput", true, now + 50);
        assert!(project_pref(&rules, &id).is_category_enabled("agentInput"));
        assert!(
            !project_pref(&rules, &id)
                .rule("agentInput")
                .allows(now + 40, now + 100)
        );
    }

    #[test]
    fn project_matching_uses_canonical_paths_and_rejects_roots() {
        assert!(!looks_like_project(""));
        assert!(!looks_like_project("/"));
        assert!(!looks_like_project("/Applications/Foo.app/Contents"));
        assert!(looks_like_project("/work/monocode"));

        let projects = json!([{
            "id": "repo:1",
            "name": "monocode",
            "detail": "/work/monocode",
            "kind": "repository",
            "paths": ["/work/monocode/"]
        }]);
        assert_eq!(
            known_project_id(&projects, "/work/monocode"),
            Some("repo:1".into())
        );
        assert_eq!(
            known_project_id(&projects, "/work/other"),
            Some("local:/work/other".into())
        );
    }

    #[test]
    fn a_null_mute_is_forever_and_a_timestamp_suppresses_through_the_millisecond_before_it() {
        let forever = ProjectPreference::from_json(&json!({"mutedUntil": null}));
        assert_eq!(forever.mute, Mute::Indefinite);
        assert!(!forever.rule("agentInput").enabled);
        assert_eq!(forever.muted_until(), None);

        let timed = ProjectPreference::from_json(&json!({"mutedUntil": 5_000}));
        assert_eq!(timed.muted_until(), Some(5_000));
        let rule = timed.rule("agentInput");
        assert!(rule.enabled);
        assert_eq!(rule.after, 4_999);
        assert!(!rule.allows(4_999, 6_000), "raised before the deadline");
        assert!(rule.allows(5_000, 6_000));

        let none = ProjectPreference::from_json(&json!({}));
        assert_eq!(none.mute, Mute::None);
        assert!(none.rule("agentInput").allows(1, 2));
    }

    #[test]
    fn a_banner_tag_names_its_target_again() {
        for target in [
            Target::Session(42),
            Target::Reminder {
                session_id: 7,
                due_at: 1_700_000_000_000,
            },
        ] {
            assert_eq!(Target::from_tag(&target.tag(3)), Some(target));
        }
        assert_ne!(Target::Session(1).tag(1), Target::Session(1).tag(2));
        for bad in [
            "",
            "monocode-session:x:1",
            "monocode-session:1",
            "monocode-session:1:x",
            "monocode-reminder:1",
            "other:1:2",
        ] {
            assert_eq!(Target::from_tag(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_banner_body_is_the_first_paragraph_cut_at_240_utf16_units() {
        assert_eq!(
            clip_body("\n\n  Fix   the\n build \n\nSecond"),
            "Fix the build"
        );
        assert_eq!(clip_body("   \n"), "");
        let exact = "a".repeat(240);
        assert_eq!(clip_body(&exact), exact);
        let long = "a".repeat(300);
        assert_eq!(clip_body(&long), format!("{}…", "a".repeat(239)));
        let astral = "😀".repeat(200);
        let clipped = clip_body(&astral);
        assert_eq!(clipped, format!("{}…", "😀".repeat(119)));
        assert!(clipped.chars().count() < 240 && clipped.ends_with('…'));
    }
}
