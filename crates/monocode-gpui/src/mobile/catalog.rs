//! The phone's session cards and model IDs, independent of whether a
//! conversation has been materialized on the desktop.
use crate::{pickers, settings::ModelChoice};
use monocode_core::{
    mobile::CatalogSession,
    provider::Kind,
    store::{MobileSessionMetadata, Session},
};
use std::collections::HashMap;

/// Read each checkout once per publication. Mobile republishes every few
/// seconds for every session's checkout, so this reads HEAD from disk rather
/// than starting Git; the last cached snapshot covers anything it can't read.
/// This runs after releasing the database lock, never on the UI thread.
pub(crate) fn checkout_branch(cwd: &str, branches: &mut HashMap<String, String>) -> String {
    let key = monocode_core::files::path_key(cwd);
    if let Some(branch) = branches.get(&key) {
        return branch.clone();
    }
    let branch = monocode_core::git::Checkout::find(std::path::Path::new(cwd))
        .and_then(|checkout| checkout.branch())
        .or_else(|| crate::git_status::get(cwd).and_then(|state| state.current))
        .unwrap_or_default();
    branches.insert(key, branch.clone());
    branch
}

pub(crate) struct LiveSession {
    pub loaded: bool,
    pub metadata: MobileSessionMetadata,
    pub busy: bool,
    pub waiting: Option<&'static str>,
}

/// The phone keeps model choices across desktop versions. Keep the
/// provider-qualified keys on the wire and native CLI IDs inside the desktop.
pub(crate) fn model_id(kind: Kind, model: Option<&str>) -> String {
    let native = model.and_then(|id| monocode_core::store::native_model(id, kind.id()));
    monocode_core::catalog::phone_model(native.as_deref(), kind.id())
}

/// An implicit provider default selects its actual row in the phone's sheet,
/// Explicit IDs and moving aliases survive.
pub(crate) fn current_model_id(
    kind: Kind,
    model: Option<&str>,
    models: &[monocode_core::catalog::Model],
) -> String {
    let native = model.and_then(|id| monocode_core::store::native_model(id, kind.id()));
    model_id(
        kind,
        native.as_deref().or_else(|| {
            models
                .iter()
                .find(|model| model.default)
                .or_else(|| models.first())
                .map(|model| model.id.as_str())
        }),
    )
}

/// Hidden models leave the phone's sheet, except the row the session resolves
/// to, which may be an implicit provider default. Compare wire IDs and model
/// aliases so native, provider-qualified, Tauri-style and alias keys all match.
pub(crate) fn visible_models(
    kind: Kind,
    current: Option<&str>,
    rows: Vec<monocode_core::catalog::Model>,
    hidden: &[ModelChoice],
) -> Vec<monocode_core::catalog::Model> {
    rows.into_iter()
        .filter(|row| {
            let id = model_id(kind, Some(&row.id));
            current == Some(id.as_str())
                || !hidden.iter().any(|choice| {
                    choice.provider == kind.id()
                        && choice.model.as_deref().is_some_and(|model| {
                            model_id(kind, Some(model)) == id || row.matches(kind, model)
                        })
                })
        })
        .collect()
}

pub(crate) fn metadata(
    saved: &MobileSessionMetadata,
    live: Option<&LiveSession>,
) -> MobileSessionMetadata {
    let mut value = live
        .filter(|live| live.loaded)
        .map_or_else(|| saved.clone(), |live| live.metadata.clone());
    if let Some(branch) = live
        .and_then(|live| live.metadata.branch.as_ref())
        .filter(|branch| !branch.is_empty())
    {
        value.branch = Some(branch.clone());
    }
    if value.worktree_removed {
        value.branch = None;
        value.worktree_cwd = None;
    }
    value
}

pub(crate) fn session(
    summary: &Session,
    id: &str,
    project: &str,
    metadata: &MobileSessionMetadata,
    live: Option<&LiveSession>,
    fallback_branch: &str,
) -> CatalogSession {
    let kind = Kind::from_id(&summary.provider);
    CatalogSession {
        id: id.to_owned(),
        project_id: project.to_owned(),
        title: monocode_core::session_title::display_title(&summary.title, &summary.provider)
            .to_owned(),
        harness: summary.provider.clone(),
        model: model_id(kind, metadata.model.as_deref()),
        model_name: pickers::cached_model_name(kind, metadata.model.as_deref()).to_string(),
        branch: if metadata.worktree_removed {
            String::new()
        } else {
            metadata
                .branch
                .as_deref()
                .filter(|branch| !branch.is_empty())
                .unwrap_or(fallback_branch)
                .to_owned()
        },
        runtime_mode: metadata.access.id().to_owned(),
        updated_at: summary.updated_at,
        busy: live.is_some_and(|live| live.busy),
        live: live.is_some(),
        draft: false,
        mono_id: None,
        worktree_path: (!metadata.worktree_removed)
            .then(|| metadata.worktree_cwd.clone())
            .flatten(),
        waiting: live.and_then(|live| live.waiting).map(str::to_owned),
        work_item: summary.work_item.as_ref().map(|item| {
            monocode_core::mobile::catalog::CatalogWorkItem {
                kind: item.kind.clone(),
                number: item.number,
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::{agent::AccessMode, store::Store};
    use std::path::Path;

    #[test]
    fn mobile_model_ids_accept_both_desktop_id_formats() {
        for (kind, wire, native) in [
            (Kind::Claude, "claude:opus", "opus"),
            (Kind::Claude, "claude:opus-5-5", "claude-opus-5-5"),
            (Kind::Claude, "claude:opus-4.6", "claude-opus-4-6"),
            (Kind::Codex, "codex:gpt-6.1-sol", "gpt-6.1-sol"),
            (
                Kind::OpenCode,
                "opencode:anthropic/claude-opus",
                "anthropic/claude-opus",
            ),
        ] {
            assert_eq!(model_id(kind, Some(native)), wire);
            assert_eq!(model_id(kind, Some(wire)), wire);
            assert_eq!(
                monocode_core::store::native_model(wire, kind.id()).as_deref(),
                Some(native)
            );
        }
        assert_eq!(model_id(Kind::Claude, None), "claude:default");
        assert_eq!(
            monocode_core::store::native_model("claude:default", "claude"),
            None
        );
    }

    #[test]
    fn a_hidden_implicit_default_stays_in_the_phone_model_list() {
        let row =
            |id: &str, alias_target: Option<&str>, default: bool| monocode_core::catalog::Model {
                id: id.into(),
                name: id.into(),
                alias_target: alias_target.map(Into::into),
                efforts: Vec::new(),
                default_effort: None,
                fast: false,
                thinking: false,
                default,
                tiers: Vec::new(),
                controls: Vec::new(),
            };
        let rows = vec![
            row("claude-opus-5-5", None, true),
            row("claude-sonnet-5-5", None, false),
            row("claude-haiku-4-5", None, false),
            row("fable", Some("claude-fable-5-2"), false),
        ];
        let hide = |model: &str| ModelChoice {
            provider: "claude".into(),
            model: Some(model.into()),
        };
        let hidden = [
            hide("claude-opus-5-5"),
            hide("claude:haiku-4.5"),
            hide("claude-fable-5-2"),
        ];
        let ids = |current: Option<&str>| {
            visible_models(Kind::Claude, current, rows.clone(), &hidden)
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        // The chat has no explicit model, so it resolves to the default row.
        let current = current_model_id(Kind::Claude, None, &rows);
        assert_eq!(current, "claude:opus-5-5");
        assert_eq!(
            ids(Some(&current)),
            ["claude-opus-5-5", "claude-sonnet-5-5"]
        );
        // Another provider's sheet keeps hiding it.
        assert_eq!(ids(None), ["claude-sonnet-5-5"]);
    }

    #[test]
    fn saved_and_live_mobile_cards_keep_the_same_titles_models_branches_and_worktrees() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("claude", "/project").unwrap();
        summary.title = "claude · Fix mobile parity".into();
        let saved = MobileSessionMetadata {
            model: Some("claude-opus-5-5".into()),
            branch: Some("feature/mobile".into()),
            worktree_cwd: Some("/project-worktrees/mobile".into()),
            access: AccessMode::Auto,
            ..Default::default()
        };
        let cold = session(
            &summary,
            "session",
            "project",
            &metadata(&saved, None),
            None,
            "main",
        );
        assert_eq!(cold.title, "Fix mobile parity");
        assert_eq!(cold.model, "claude:opus-5-5");
        assert_eq!(cold.model_name, "Claude Opus 5.5");
        assert_eq!(cold.branch, "feature/mobile");
        assert_eq!(
            cold.worktree_path.as_deref(),
            Some("/project-worktrees/mobile")
        );
        assert_eq!(cold.runtime_mode, "auto");
        let mut live = LiveSession {
            loaded: false,
            metadata: Default::default(),
            busy: false,
            waiting: None,
        };
        let mut opening = session(
            &summary,
            "session",
            "project",
            &metadata(&saved, Some(&live)),
            Some(&live),
            "main",
        );
        opening.live = false;
        assert_eq!(
            opening, cold,
            "an opening or evicted view must not replace saved fields with defaults"
        );
        live.loaded = true;
        live.metadata = saved.clone();
        let mut loaded = session(
            &summary,
            "session",
            "project",
            &metadata(&saved, Some(&live)),
            Some(&live),
            "main",
        );
        loaded.live = false;
        assert_eq!(loaded, cold);
        live.metadata.model = Some("sonnet".into());
        live.metadata.branch = Some("new-branch".into());
        live.metadata.worktree_cwd = Some("/new-copy".into());
        live.metadata.access = AccessMode::FullAccess;
        live.busy = true;
        live.waiting = Some("approval");
        let changed = session(
            &summary,
            "session",
            "project",
            &metadata(&saved, Some(&live)),
            Some(&live),
            "main",
        );
        assert_eq!(changed.model, "claude:sonnet");
        assert_eq!(changed.branch, "new-branch");
        assert_eq!(changed.worktree_path.as_deref(), Some("/new-copy"));
        assert_eq!(changed.runtime_mode, "full-access");
        assert_eq!(changed.waiting.as_deref(), Some("approval"));
        assert!(changed.busy);
    }

    #[test]
    fn a_linked_pull_request_reaches_the_phone_row() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("claude", "/project").unwrap();
        let card = |summary: &Session| {
            let saved = MobileSessionMetadata::default();
            serde_json::to_value(session(
                summary,
                "id",
                "project",
                &metadata(&saved, None),
                None,
                "main",
            ))
            .unwrap()
        };
        assert!(card(&summary).get("workItem").is_none());
        summary.work_item = Some(monocode_core::session_groups::WorkItem {
            kind: "pr".into(),
            repo: "owner/repo".into(),
            number: 1330,
            url: "https://github.com/owner/repo/pull/1330".into(),
        });
        assert_eq!(
            card(&summary)["workItem"],
            serde_json::json!({"kind":"pr","number":1330})
        );
    }

    #[test]
    fn removed_worktrees_never_leak_their_saved_path_or_fall_back_to_the_checkout_branch() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/project").unwrap();
        let saved = MobileSessionMetadata {
            branch: Some("deleted".into()),
            worktree_cwd: Some("/deleted".into()),
            worktree_removed: true,
            ..Default::default()
        };
        let value = session(
            &summary,
            "id",
            "project",
            &metadata(&saved, None),
            None,
            "main",
        );
        assert_eq!(value.branch, "");
        assert!(value.worktree_path.is_none());
        let alias = MobileSessionMetadata {
            model: Some("opus".into()),
            ..Default::default()
        };
        let mut summary = summary;
        summary.provider = "claude".into();
        let value = session(&summary, "id", "project", &alias, None, "main");
        assert_eq!(
            value.model_name, "Opus",
            "a moving alias must not invent a concrete version"
        );
        assert_eq!(value.branch, "main");
    }
}
