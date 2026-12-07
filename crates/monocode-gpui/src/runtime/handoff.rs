//! The bounded recap a provider switch takes from the outgoing provider.
use super::*;
use monocode_core::agent::{AccessMode, Decision, Handoff, ProviderSwitch};
use monocode_core::transcript::edited_paths;
use std::{path::Path, sync::mpsc, time::Instant};

/// The outgoing provider is asked for a recap only when its turns changed
/// files: a failed or cancelled edit left nothing to recap.
pub(super) fn has_edits(rows: &[Row]) -> bool {
    !edited_paths(rows).is_empty()
}

#[allow(
    clippy::too_many_arguments,
    reason = "The turn worker's inputs, passed through as they stand"
)]
pub(super) fn prepare(
    session: i64,
    source: &ProviderSwitch,
    cwd: &str,
    user_request: &str,
    rows: &[Row],
    root: Option<std::path::PathBuf>,
    user_cancel: Arc<AtomicBool>,
    resolve_binary: &dyn Fn(Kind) -> Option<std::path::PathBuf>,
) -> Handoff {
    let kind = Kind::from_id(&source.from);
    let cwd = if source.cwd.is_empty() {
        cwd
    } else {
        &source.cwd
    };
    let mut brief = String::new();
    let mut binding = source.provider_id.clone();
    let has_edits = has_edits(rows);
    if !source.skip_outgoing_recap
        && source.provider_id.is_some()
        && has_edits
        && !user_cancel.load(Ordering::Relaxed)
        && let Some(binary) = resolve_binary(kind)
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let timer_cancel = cancel.clone();
        let (settled, settlement) = mpsc::channel();
        let timer = std::thread::spawn(move || {
            let started = Instant::now();
            loop {
                if user_cancel.load(Ordering::Relaxed)
                    || started.elapsed() >= Duration::from_secs(45)
                {
                    timer_cancel.store(true, Ordering::Relaxed);
                    break;
                }
                match settlement.recv_timeout(Duration::from_millis(25)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        });
        let mut account = source.account.clone();
        account.attach_root(root.as_deref());
        let request = Request {
            owner: Some(session),
            kind,
            binary,
            cwd: cwd.into(),
            prompt: monocode_core::response::outgoing_handoff_prompt(user_request),
            provider_id: source.provider_id.clone(),
            model: source.model.clone(),
            settings: Settings {
                account,
                model: source.model.clone(),
                model_settings: source.model_settings.clone(),
                effort: source.effort.clone(),
                fast: source.fast,
                service_tier: source.service_tier.clone(),
                thinking: source.thinking,
                access: AccessMode::Supervised,
                ..Default::default()
            },
            turn: Default::default(),
        };
        let (controls, control_rx) = mpsc::channel();
        let _ = provider::run_with_controls(request, cancel, Some(control_rx), |events| {
            for event in events {
                match event {
                    Event::Text(text) => {
                        // Read at most 64 KiB of the recap; the brief kept from it is
                        // limited to 1,800 characters. An oversized recap is cut,
                        // not failed, so the switch adds no provider failure.
                        if brief.len() < 64 * 1024 {
                            let mut end = text.len().min(64 * 1024 - brief.len());
                            while !text.is_char_boundary(end) {
                                end -= 1;
                            }
                            brief.push_str(&text[..end]);
                        }
                    }
                    Event::SessionId(id) => binding = Some(id),
                    Event::Approval(request) => {
                        let _ = controls.send(Control {
                            approval_instance: Some(request.instance),
                            id: request.id,
                            decision: Decision::Deny,
                        });
                    }
                    Event::Question(request) => {
                        let _ = controls.send(Control {
                            approval_instance: None,
                            id: request.id,
                            decision: Decision::Deny,
                        });
                    }
                    _ => {}
                }
            }
            Ok(())
        });
        let _ = settled.send(());
        let _ = timer.join();
    }
    if let Some(id) = &source.provider_id {
        provider::forget_session(kind, id, &source.account.id, Path::new(cwd));
    }
    if let Some(id) = binding.filter(|id| Some(id) != source.provider_id.as_ref()) {
        provider::forget_session(kind, &id, &source.account.id, Path::new(cwd));
    }
    Handoff {
        from: source.from.clone(),
        brief: monocode_core::response::choose_handoff_brief(&brief, rows),
    }
}
