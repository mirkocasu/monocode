//! The workspace catalog a phone polls, and the session pages it browses.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// How many of a project's sessions the workspace poll carries; the sessions
/// sheet pages through the rest with `sessions.list`.
const RECENT_SESSIONS: usize = 20;
const SESSION_PAGE_MAX: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    pub projects: Vec<CatalogProject>,
    pub monos: Vec<CatalogMono>,
    pub sessions: Vec<CatalogSession>,
    #[serde(default)]
    pub mono_tools: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub mono_files: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogProject {
    pub id: String,
    pub path: String,
    pub name: String,
    pub machine: String,
    pub branch: String,
    pub color: String,
    pub additions: u64,
    pub deletions: u64,
    pub default_harness: String,
    pub default_model_name: String,
    pub default_runtime_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mascot: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogMono {
    pub id: String,
    pub name: String,
    pub mascot: String,
    pub color: String,
    pub project_ids: Vec<String>,
    pub unread: u64,
    pub status: String,
    pub busy: bool,
    pub live: bool,
    pub last_message: String,
    pub last_active_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsessions: Option<crate::mono::Subsessions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogWorkItem {
    pub kind: String,
    pub number: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSession {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub harness: String,
    pub model: String,
    pub model_name: String,
    pub branch: String,
    pub runtime_mode: String,
    pub updated_at: u64,
    pub busy: bool,
    pub live: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mono_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<CatalogWorkItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPage<'a> {
    pub sessions: Vec<&'a CatalogSession>,
    pub has_more: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceCatalog<'a> {
    pub projects: &'a [CatalogProject],
    pub monos: &'a [CatalogMono],
    pub sessions: Vec<&'a CatalogSession>,
    pub addresses: Vec<monocode_mobile_link::Address>,
    pub mono_tools: bool,
    pub push: bool,
    pub mono_files: bool,
}

/// The workspace poll's sessions: each project's most recent, every busy one,
/// and every Mono's. `sessions` is newest first, as the catalog is sorted.
pub fn recent_sessions(sessions: &[CatalogSession]) -> Vec<&CatalogSession> {
    let mut per_project: HashMap<&str, usize> = HashMap::new();
    sessions
        .iter()
        .filter(|session| {
            let count = per_project.entry(session.project_id.as_str()).or_default();
            *count += 1;
            *count <= RECENT_SESSIONS || session.busy || session.mono_id.is_some()
        })
        .collect()
}

/// One page of a project's sessions, newest first, optionally matching a query
/// against title, model and branch.
pub fn session_page<'a>(sessions: &'a [CatalogSession], params: &Value) -> SessionPage<'a> {
    let project = params["projectId"].as_str().unwrap_or("");
    let query = params["query"].as_str().unwrap_or("").trim().to_lowercase();
    let offset = params["offset"].as_u64().unwrap_or(0) as usize;
    let limit = (params["limit"].as_u64().unwrap_or(30) as usize).clamp(1, SESSION_PAGE_MAX);
    // The Sessions screen's filters: active since a time, and providers left out.
    let since = params["since"].as_f64().unwrap_or(0.0);
    let hidden: Vec<&str> = params["hiddenHarnesses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let matches: Vec<&CatalogSession> = sessions
        .iter()
        .filter(|session| session.project_id == project)
        .filter(|session| since <= 0.0 || (session.updated_at as f64) >= since)
        .filter(|session| !hidden.contains(&session.harness.as_str()))
        .filter(|session| {
            query.is_empty()
                || [&session.title, &session.model, &session.branch]
                    .iter()
                    .any(|value| value.to_lowercase().contains(&query))
        })
        .collect();
    let page: Vec<&CatalogSession> = matches.iter().skip(offset).take(limit).copied().collect();
    SessionPage {
        has_more: offset + page.len() < matches.len(),
        sessions: page,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(id: &str, project_id: &str) -> CatalogSession {
        CatalogSession {
            id: id.into(),
            project_id: project_id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_poll_carries_recent_sessions_and_pages_serve_the_rest() {
        let mut sessions: Vec<CatalogSession> = (0..30)
            .map(|i| CatalogSession {
                title: format!("Task {i}"),
                busy: i == 25,
                ..session(&format!("s{i}"), "p")
            })
            .collect();
        sessions.push(CatalogSession {
            mono_id: Some("mono".into()),
            ..session("m", "p")
        });
        let recent = recent_sessions(&sessions);
        assert_eq!(recent.len(), RECENT_SESSIONS + 2);
        assert!(recent.iter().any(|s| s.id == "s25"));

        let page = session_page(&sessions, &json!({"projectId":"p","offset":28,"limit":10}));
        assert_eq!(page.sessions.len(), 3);
        assert!(!page.has_more);
        let page = session_page(&sessions, &json!({"projectId":"p","limit":2}));
        assert!(page.has_more);
        let found = session_page(&sessions, &json!({"projectId":"p","query":"task 2"}));
        assert_eq!(found.sessions.len(), 11);
        let filtered = vec![
            CatalogSession {
                harness: "claude".into(),
                updated_at: 200,
                ..session("a", "p")
            },
            CatalogSession {
                harness: "codex".into(),
                updated_at: 300,
                ..session("b", "p")
            },
            CatalogSession {
                harness: "claude".into(),
                updated_at: 100,
                ..session("c", "p")
            },
        ];
        let ids = |params: Value| -> Vec<String> {
            session_page(&filtered, &params)
                .sessions
                .into_iter()
                .map(|s| s.id.clone())
                .collect()
        };
        assert_eq!(ids(json!({"projectId":"p","since":150})), ["a", "b"]);
        assert_eq!(
            ids(json!({"projectId":"p","hiddenHarnesses":["codex"]})),
            ["a", "c"]
        );
        assert!(session_page(&sessions, &json!({"projectId":"q"}))
            .sessions
            .is_empty());
    }
}
