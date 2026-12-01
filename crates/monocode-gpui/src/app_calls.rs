//! What serves an app call the same way for an Operator thread and for a Mono:
//! the request-id rule, with a durable receipt for calls that change something,
//! and the account profiles `models.list` asks the catalog about.
use crate::runtime::{Database, locked};
use gpui::{Context, Window};
use monocode_core::{
    accounts::Profile,
    app_access::ledger::{Begin, Ledger, fingerprint, parse_receipt},
    mono::{api, bridge::Call},
    provider::Kind,
    time::now_ms,
};
use serde_json::Value;

/// Accepts `call`, or answers it from an earlier one with the same request id.
/// A call that changes something looks for a stored receipt first; once there
/// is none (or the call is read-only), `dispatch` runs it.
pub(crate) fn begin<T: 'static>(
    this: &mut T,
    ledger: fn(&mut T) -> &mut Ledger,
    call: Call,
    store: Database,
    cx: &mut Context<T>,
    dispatch: impl FnOnce(&mut T, Call, &mut Window, &mut Context<T>) + 'static,
) {
    let seen = fingerprint(&call.action, &call.input);
    match ledger(this).begin(call.session, &call.request_id, &seen) {
        Begin::Replay(result) => {
            let _ = call.reply.send(result);
        }
        Begin::Busy => {
            let _ = call.reply.send(Err(
                "Request is still running; retry with the same request ID".into(),
            ));
        }
        Begin::Fresh => {
            let lookup = (!api::read_only(&call.action)).then(|| {
                let key = ledger(this).receipt_key(call.session, &call.request_id);
                cx.background_executor()
                    .spawn(async move { locked(&store)?.setting(&key) })
            });
            cx.spawn(async move |this, cx| {
                let stored = match lookup {
                    Some(lookup) => lookup.await,
                    None => Ok(None),
                };
                let _ = this.update_in(cx, |this, window, cx| {
                    let (session, request) = (call.session, call.request_id.clone());
                    let receipt = stored.and_then(|raw| {
                        raw.map(|raw| parse_receipt(&raw, now_ms()))
                            .transpose()
                            .map(Option::flatten)
                    });
                    match receipt {
                        Ok(None) => dispatch(this, call, window, cx),
                        Ok(Some(receipt)) => {
                            let result = ledger(this).recall(session, &request, receipt, &seen);
                            let _ = call.reply.send(result);
                        }
                        Err(error) => {
                            // A failed read is not a missing receipt: replaying the
                            // action could repeat a mutation that already committed.
                            ledger(this).release(session, &request);
                            let _ = call
                                .reply
                                .send(Err(format!("Could not read app result: {error}")));
                        }
                    }
                });
            })
            .detach();
        }
    }
}

/// Ends a call in the ledger. Returns the receipt (its key and text) to store
/// when the call changed something; a read-only call leaves none.
pub(crate) fn settle(
    ledger: &mut Ledger,
    call: &Call,
    result: &Result<Value, String>,
) -> Option<(String, String)> {
    let seen = fingerprint(&call.action, &call.input);
    let receipt = ledger.settle(
        call.session,
        &call.request_id,
        &seen,
        result,
        api::read_only(&call.action),
        now_ms(),
    )?;
    Some((ledger.receipt_key(call.session, &call.request_id), receipt))
}

/// Runs on a worker. The reply of a call that changed something waits for this.
pub(crate) fn store_receipt(store: &Database, key: &str, receipt: &str) -> Result<(), String> {
    locked(store)?
        .save_setting(key, receipt)
        .map_err(|error| format!("Could not persist app result: {error}"))
}

/// Ends a call with its result, answering it once its receipt is stored so a
/// reply is never lost to a restart.
pub(crate) fn finish<T: 'static>(
    ledger: &mut Ledger,
    call: Call,
    result: Result<Value, String>,
    store: &Database,
    cx: &mut Context<T>,
) {
    let Some((key, receipt)) = settle(ledger, &call, &result) else {
        let _ = call.reply.send(result);
        return;
    };
    let store = store.clone();
    let saved = cx
        .background_executor()
        .spawn(async move { store_receipt(&store, &key, &receipt) });
    cx.spawn(async move |_, _| {
        let _ = call.reply.send(saved.await.and(result));
    })
    .detach();
}

/// The account `models.list` probes each provider with: the asking session's
/// own for its provider, the selected one for any other.
pub(crate) fn catalog_profiles(
    asker: Option<(&str, &Profile)>,
    project: &str,
    cx: &gpui::App,
) -> Vec<(Kind, Profile)> {
    Kind::ALL
        .into_iter()
        .map(|kind| {
            let profile = asker
                .filter(|(provider, _)| *provider == kind.id())
                .map(|(_, account)| account.clone())
                .unwrap_or_else(|| {
                    crate::accounts::get(cx)
                        .map(|center| center.read(cx).selected(kind, project))
                        .unwrap_or_default()
                });
            (kind, profile)
        })
        .collect()
}
