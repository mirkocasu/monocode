//! What the Changes panel, the review pane and the phone all do to a
//! checkout besides reading it: the questions asked before something is
//! lost, and the commit, push and pull request steps with the provider that
//! writes their text. Nothing here is a view.
use crate::{git_status::FileStatus, outside::Outside};
use gpui::{App, PromptLevel, Window};
use monocode_core::{
    agent::{AccessMode, Settings},
    provider::{self, Event, Kind, Request},
    scm::{self, ChangedFile},
    util::paths::basename,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// `window.alert`.
pub(crate) fn fail(error: String, window: &mut Window, cx: &mut App) {
    drop(window.prompt(PromptLevel::Warning, &error, None, &["OK"], cx));
}
/// A native confirmation with the OK label it was given.
pub(crate) fn confirm(
    message: String,
    ok: &'static str,
    destructive: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Task<bool> {
    let answer = window.prompt(
        if destructive {
            PromptLevel::Critical
        } else {
            PromptLevel::Warning
        },
        &message,
        None,
        &[
            gpui::PromptButton::ok(ok),
            gpui::PromptButton::cancel("Cancel"),
        ],
        cx,
    );
    cx.background_executor()
        .spawn(async move { matches!(answer.await, Ok(0)) })
}
/// The question and button that confirm discarding one file's changes.
pub(crate) fn discard_question(file: &ChangedFile) -> (String, &'static str) {
    let name = basename(&file.relative);
    if FileStatus::parse(&file.status) == FileStatus::Untracked {
        (format!("Delete untracked file {name}?"), "Delete")
    } else {
        (
            format!("Discard changes in {name}? This cannot be undone."),
            "Discard",
        )
    }
}

/// A provider CLI and model for one-off text, `None` for its default model.
pub(crate) type TextHarness = (Kind, PathBuf, Option<String>);
/// pick_text_harness's arguments.
pub(crate) type HarnessChoice = (Kind, Option<(Kind, Option<String>)>);

/// `chosen` (the background model picked in Settings) when
/// installed, else `preferred`, then Claude Code, then Codex on their default
/// models.
pub(crate) fn pick_text_harness(
    outside: Option<&dyn Outside>,
    preferred: Kind,
    chosen: Option<(Kind, Option<String>)>,
) -> Option<TextHarness> {
    let binary = |kind| outside?.binary(kind);
    chosen
        .and_then(|(kind, model)| binary(kind).map(|binary| (kind, binary, model)))
        .or_else(|| {
            [preferred, Kind::Claude, Kind::Codex]
                .into_iter()
                .find_map(|kind| binary(kind).map(|binary| (kind, binary, None)))
        })
}

/// A message for the staged changes, written by a
/// read-only turn of `kind`. Blocking.
pub(crate) fn generate_commit_message(
    harness: TextHarness,
    cwd: PathBuf,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let kind = harness.0;
    let context = scm::staged_context(&cwd)?;
    let prompt =
        scm::commit_message_prompt(context.branch.as_deref(), &context.summary, &context.patch);
    let output = text_prompt(harness, cwd, prompt, cancel)?;
    scm::parse_commit_message(&output).ok_or_else(|| {
        let snippet: String = output
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        if snippet.is_empty() {
            format!(
                "Could not generate a commit message. {} returned no text.",
                kind.label()
            )
        } else {
            format!("Could not generate a commit message. Model replied: {snippet}")
        }
    })
}

/// Writes the pull request's text (the commits when no provider can), runs
/// `gh pr create`, and returns the new pull request's URL. Blocking.
pub(crate) fn create_pr_blocking(
    harness: Option<TextHarness>,
    cwd: &std::path::Path,
) -> Result<String, String> {
    let range = scm::range_context(cwd)?;
    let parsed = harness.and_then(|harness| {
        let output = text_prompt(
            harness,
            cwd.to_path_buf(),
            scm::pr_content_prompt(&range),
            Arc::new(AtomicBool::new(false)),
        )
        .ok()?;
        scm::parse_pr_content(&output)
    });
    let first = range.commit_summary.lines().next().unwrap_or("").trim();
    let title = parsed
        .as_ref()
        .map(|(t, _)| t.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| (!first.is_empty()).then(|| first.to_owned()))
        .unwrap_or_else(|| format!("Update {}", range.head));
    let body = parsed
        .map(|(_, b)| b)
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| range.commit_summary.trim().to_owned());
    scm::pr_create(cwd, &title, &body, &range.base, &range.head)
}

/// A read-only one-shot turn: the final assistant message's text.
fn text_prompt(
    (kind, binary, model): TextHarness,
    cwd: PathBuf,
    prompt: String,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let request = Request {
        owner: None,
        kind,
        binary,
        cwd,
        prompt,
        provider_id: None,
        model,
        settings: Settings {
            access: AccessMode::ReadOnly,
            ..Default::default()
        },
        turn: Default::default(),
    };
    let mut text = String::new();
    provider::run(request, cancel.clone(), |events| {
        if cancel.load(Ordering::SeqCst) {
            return Err("Cancelled".into());
        }
        for event in events {
            match event {
                Event::BeginAssistant => text.clear(),
                Event::Text(chunk) => text.push_str(&chunk),
                _ => {}
            }
        }
        Ok(())
    })?;
    Ok(text)
}

/// Commits what is staged, then pushes when asked. The caller holds the
/// checkout's mutation turn, [`crate::git_status::mutate`].
pub(crate) fn commit_and_push(
    root: &Path,
    message: &str,
    amend: bool,
    push: bool,
) -> Result<(), String> {
    scm::commit(root, message, amend)?;
    if push {
        scm::push(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outside::fake::Fake;

    #[test]
    fn the_text_harness_is_found_through_the_seam() {
        let fake = Fake {
            missing: vec![Kind::Claude],
            ..Default::default()
        };
        let harness = pick_text_harness(Some(&fake), Kind::Claude, None).unwrap();
        assert_eq!(harness.0, Kind::Codex);
        assert_eq!(harness.1, PathBuf::from("/fake/codex"));
        assert_eq!(fake.asked("binary"), 3);

        let chosen = Some((Kind::Pi, Some("small".to_owned())));
        let harness = pick_text_harness(Some(&fake), Kind::Claude, chosen).unwrap();
        assert_eq!(
            harness,
            (Kind::Pi, PathBuf::from("/fake/pi"), Some("small".into()))
        );
    }

    #[test]
    fn without_a_seam_no_provider_is_installed() {
        assert!(pick_text_harness(None, Kind::Claude, None).is_none());
        assert!(pick_text_harness(None, Kind::Claude, Some((Kind::Codex, None))).is_none());
    }
}
