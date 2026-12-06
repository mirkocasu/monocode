//! The idempotency rule of app calls, the same for Operator threads and Monos:
//! a request id replays its result when the input is the same, is refused when
//! it differs, and only calls that change something leave a durable receipt.
use crate::store::keys;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

type Key = (i64, String);
pub type Outcome = Result<Value, String>;

/// A receipt older than this is not replayed.
const RECEIPT_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const MISMATCH: &str = "Request ID was already used with different input";

pub fn fingerprint(action: &str, input: &Value) -> String {
    crate::util::ids::content_hash(&format!("{action}:{input}"))
}

/// What a request id means when a call arrives.
pub enum Begin {
    /// Answer with this and run nothing.
    Replay(Outcome),
    /// The same request is still running.
    Busy,
    /// Run it. A read-only call can be dispatched at once; any other call
    /// first looks for a stored receipt.
    Fresh,
}

pub struct Ledger {
    capacity: usize,
    receipt_key: fn(i64, &str) -> String,
    results: HashMap<Key, (String, Outcome)>,
    order: VecDeque<Key>,
    pending: HashSet<Key>,
}
impl Ledger {
    pub fn new(capacity: usize, receipt_key: fn(i64, &str) -> String) -> Self {
        Self {
            capacity,
            receipt_key,
            results: HashMap::new(),
            order: VecDeque::new(),
            pending: HashSet::new(),
        }
    }
    /// Drops the results held in memory, as eviction does; stored receipts stay.
    pub fn forget_cached(&mut self) {
        self.results.clear();
        self.order.clear();
    }
    pub fn receipt_key(&self, session: i64, request: &str) -> String {
        (self.receipt_key)(session, request)
    }
    pub fn begin(&mut self, session: i64, request: &str, fingerprint: &str) -> Begin {
        let key = (session, request.to_owned());
        if let Some((seen, outcome)) = self.results.get(&key) {
            return Begin::Replay(replay(seen, outcome.clone(), fingerprint));
        }
        if self.pending.insert(key) {
            Begin::Fresh
        } else {
            Begin::Busy
        }
    }
    /// Ends a request that ran nothing, or answers it from a stored receipt.
    pub fn release(&mut self, session: i64, request: &str) {
        self.pending.remove(&(session, request.to_owned()));
    }
    /// The answer a stored receipt gives to a call with this fingerprint.
    pub fn recall(
        &mut self,
        session: i64,
        request: &str,
        receipt: Receipt,
        fingerprint: &str,
    ) -> Outcome {
        self.release(session, request);
        replay(&receipt.fingerprint, receipt.outcome, fingerprint)
    }
    /// Ends a request with its result. Returns the receipt to store when the
    /// call changed something; a read-only call is not remembered.
    pub fn settle(
        &mut self,
        session: i64,
        request: &str,
        fingerprint: &str,
        outcome: &Outcome,
        read_only: bool,
        now: u64,
    ) -> Option<String> {
        let key = (session, request.to_owned());
        self.pending.remove(&key);
        if read_only {
            return None;
        }
        while self.order.len() >= self.capacity {
            match self.order.pop_front() {
                Some(oldest) => self.results.remove(&oldest),
                None => break,
            };
        }
        self.order.push_back(key.clone());
        self.results
            .insert(key, (fingerprint.to_owned(), outcome.clone()));
        Some(json!([fingerprint, outcome, now]).to_string())
    }
}

fn replay(seen: &str, outcome: Outcome, fingerprint: &str) -> Outcome {
    if seen == fingerprint {
        outcome
    } else {
        Err(MISMATCH.into())
    }
}

pub struct Receipt {
    fingerprint: String,
    outcome: Outcome,
}
/// A stored receipt, or None when it is older than its lifetime. Receipts
/// written before they carried a time never expire.
pub fn parse_receipt(raw: &str, now: u64) -> Result<Option<Receipt>, String> {
    let (fingerprint, outcome, at): (String, Outcome, Option<u64>) =
        serde_json::from_str::<(String, Outcome, Option<u64>)>(raw)
            .or_else(|_| serde_json::from_str::<(String, Outcome)>(raw).map(|(f, o)| (f, o, None)))
            .map_err(|e| e.to_string())?;
    if at.is_some_and(|at| now.saturating_sub(at) > RECEIPT_LIFETIME_MS) {
        return Ok(None);
    }
    Ok(Some(Receipt {
        fingerprint,
        outcome,
    }))
}

/// Deletes the stored receipts, of Operator threads and Monos, that are past
/// their lifetime. One that cannot be read stays: a lookup reports it rather
/// than running its call again.
pub fn forget_expired(store: &crate::store::Store, now: u64) -> Result<usize, String> {
    let mut removed = 0;
    for prefix in [keys::APP_RECEIPT, keys::OPERATOR_RECEIPT] {
        removed += store
            .forget_settings_where(prefix, |raw| matches!(parse_receipt(raw, now), Ok(None)))?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> Ledger {
        Ledger::new(2, |session, request| format!("receipt:{session}:{request}"))
    }

    #[test]
    fn a_request_id_replays_its_result_and_refuses_other_input() {
        let mut ledger = ledger();
        assert!(matches!(ledger.begin(1, "r", "same"), Begin::Fresh));
        assert!(matches!(ledger.begin(1, "r", "same"), Begin::Busy));
        let receipt = ledger.settle(1, "r", "same", &Ok(json!({"id":4})), false, 10);
        assert!(receipt.is_some());
        let Begin::Replay(Ok(value)) = ledger.begin(1, "r", "same") else {
            panic!("a settled request replays")
        };
        assert_eq!(value["id"], 4);
        let Begin::Replay(Err(error)) = ledger.begin(1, "r", "other") else {
            panic!("other input is refused")
        };
        assert!(error.contains("different input"));
        assert!(matches!(ledger.begin(2, "r", "same"), Begin::Fresh));
    }

    #[test]
    fn only_a_call_that_changes_something_is_remembered() {
        let mut ledger = ledger();
        ledger.begin(1, "list", "f");
        assert!(ledger
            .settle(1, "list", "f", &Ok(json!({"big":"result"})), true, 10)
            .is_none());
        assert!(matches!(ledger.begin(1, "list", "f"), Begin::Fresh));
    }

    #[test]
    fn remembered_results_are_bounded_oldest_first() {
        let mut ledger = ledger();
        for request in ["a", "b", "c"] {
            ledger.begin(1, request, "f");
            ledger.settle(1, request, "f", &Ok(json!(request)), false, 10);
        }
        assert!(matches!(ledger.begin(1, "a", "f"), Begin::Fresh));
        assert!(matches!(ledger.begin(1, "b", "f"), Begin::Replay(_)));
        assert!(matches!(ledger.begin(1, "c", "f"), Begin::Replay(_)));
    }

    #[test]
    fn a_stored_receipt_replays_until_it_expires() {
        let mut ledger = ledger();
        let stored = ledger
            .settle(1, "r", "f", &Ok(json!(7)), false, 1_000)
            .unwrap();
        let receipt = parse_receipt(&stored, 2_000).unwrap().unwrap();
        ledger.begin(9, "r", "f");
        assert_eq!(ledger.recall(9, "r", receipt, "f"), Ok(json!(7)));
        assert!(parse_receipt(&stored, 1_000 + RECEIPT_LIFETIME_MS + 1)
            .unwrap()
            .is_none());
        let legacy = json!(["f", {"Ok": 5}]).to_string();
        assert!(parse_receipt(&legacy, u64::MAX).unwrap().is_some());
        assert!(parse_receipt("not json", 0).is_err());
        assert_eq!(ledger.receipt_key(1, "r"), "receipt:1:r");
    }

    #[test]
    fn expired_receipts_leave_the_store_and_the_rest_stay() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("monocode.db")).unwrap();
        let mut ledger = ledger();
        let day = 24 * 60 * 60 * 1000;
        let old = ledger
            .settle(1, "old", "f", &Ok(json!(1)), false, day)
            .unwrap();
        let live = ledger
            .settle(1, "live", "f", &Ok(json!(2)), false, RECEIPT_LIFETIME_MS)
            .unwrap();
        let legacy = json!(["f", {"Ok": 3}]).to_string();
        let rows = [
            (keys::app_receipt(1, "old"), old.clone()),
            (keys::operator_receipt(2, "old"), old),
            (keys::app_receipt(1, "live"), live),
            (keys::app_receipt(1, "legacy"), legacy),
            (keys::app_receipt(1, "unreadable"), "not json".to_string()),
            ("workspace".to_string(), "saved tabs".to_string()),
        ];
        for (key, value) in &rows {
            store.save_setting(key, value).unwrap();
        }
        let now = day + RECEIPT_LIFETIME_MS + 1;
        assert_eq!(forget_expired(&store, now).unwrap(), 2);
        for (key, value) in &rows {
            let kept = store.setting(key).unwrap();
            if key.ends_with(&crate::util::ids::content_hash("old")) {
                assert_eq!(kept, None, "{key} expired");
            } else {
                assert_eq!(kept.as_ref(), Some(value), "{key} stays");
            }
        }
        assert_eq!(forget_expired(&store, now).unwrap(), 0);
    }
}
