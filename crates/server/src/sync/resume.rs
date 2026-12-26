//! What a resumable connection told its client, kept for a while after the connection ends, so
//! that a client that dials again is sent only the results that changed.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use tokio::time::{Duration, Instant};

/// How long the state of a connection that ended is kept.
const KEEP: Duration = Duration::from_secs(120);

/// The most connections whose state is kept. The oldest goes first.
const MOST_PARKED: usize = 10_000;

/// The most results of one query that are remembered.
const MOST_UPDATES: usize = 32;

/// A fingerprint of a result's JSON text.
pub(super) type Fingerprint = [u8; 32];

pub(super) fn fingerprint(text: &str) -> Fingerprint {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

/// What the client was told of one query.
pub(super) struct History {
    pub path: String,
    /// The arguments as the client sent them.
    pub args: Value,
    /// The version of each `QueryUpdated` and the fingerprint of its value, oldest first.
    updates: VecDeque<(u64, Fingerprint)>,
}

impl History {
    pub(super) fn new(path: &str, args: &Value) -> Self {
        Self {
            path: path.to_string(),
            args: args.clone(),
            updates: VecDeque::new(),
        }
    }

    /// The fingerprint of what the client has at `version`. `None` when it has no result yet.
    pub(super) fn at(&self, version: u64) -> Option<Fingerprint> {
        self.updates
            .iter()
            .rev()
            .find(|(at, _)| *at <= version)
            .map(|(_, fingerprint)| *fingerprint)
    }
}

/// The state of one connection.
#[derive(Default)]
pub(super) struct Record {
    pub queries: HashMap<u64, History>,
    /// No version before this can be told apart any more.
    pub oldest: u64,
}

impl Record {
    pub(super) fn updated(
        &mut self,
        query: u64,
        path: &str,
        args: &Value,
        version: u64,
        fingerprint: Fingerprint,
    ) {
        let history = self
            .queries
            .entry(query)
            .or_insert_with(|| History::new(path, args));
        history.updates.push_back((version, fingerprint));
        if history.updates.len() > MOST_UPDATES {
            history.updates.pop_front();
            if let Some((next, _)) = history.updates.front() {
                self.oldest = self.oldest.max(*next);
            }
        }
    }

    /// The query is gone: failed, removed, or replaced.
    pub(super) fn forget(&mut self, query: u64) {
        self.queries.remove(&query);
    }
}

/// A connection that ended, as a resume finds it.
pub(super) struct Parked {
    /// The database it was served from.
    pub db: usize,
    /// Who asked: only the same caller resumes it.
    pub owner: String,
    pub version: u64,
    pub record: Record,
    at: Instant,
}

impl Parked {
    pub(super) fn new(db: usize, owner: String, version: u64, record: Record) -> Self {
        Self {
            db,
            owner,
            version,
            record,
            at: Instant::now(),
        }
    }
}

static PARKED: LazyLock<Mutex<HashMap<String, Parked>>> = LazyLock::new(Mutex::default);

pub(super) fn new_session() -> String {
    refhir_fhir::new_pseudonym_key()
}

pub(super) fn park(session: String, parked: Parked) {
    let mut all = PARKED.lock().expect("parked");
    all.retain(|_, parked| parked.at.elapsed() < KEEP);
    while all.len() >= MOST_PARKED {
        let Some(oldest) = all
            .iter()
            .min_by_key(|(_, parked)| parked.at)
            .map(|(session, _)| session.clone())
        else {
            break;
        };
        all.remove(&oldest);
    }
    all.insert(session, parked);
}

/// The state parked as `session`, taken so that it resumes once.
pub(super) fn take(session: &str) -> Option<Parked> {
    PARKED
        .lock()
        .expect("parked")
        .remove(session)
        .filter(|parked| parked.at.elapsed() < KEEP)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_history_tells_what_the_client_has_at_a_version() {
        let mut record = Record::default();
        let args = json!({});
        record.updated(1, "Patient/search", &args, 3, [1; 32]);
        record.updated(1, "Patient/search", &args, 6, [2; 32]);
        let history = &record.queries[&1];
        assert_eq!(history.at(2), None);
        assert_eq!(history.at(3), Some([1; 32]));
        assert_eq!(history.at(5), Some([1; 32]));
        assert_eq!(history.at(9), Some([2; 32]));
        assert_eq!(record.oldest, 0);
    }

    #[test]
    fn an_old_version_is_lost_once_its_result_is_let_go() {
        let mut record = Record::default();
        let args = json!({});
        for version in 1..=(MOST_UPDATES as u64 + 2) {
            record.updated(1, "Patient/search", &args, version, [version as u8; 32]);
        }
        assert_eq!(record.oldest, 3);
    }

    #[test]
    fn a_parked_connection_resumes_once() {
        park(
            "s1".into(),
            Parked::new(1, "anonymous".into(), 4, Record::default()),
        );
        assert_eq!(take("s1").map(|parked| parked.version), Some(4));
        assert!(take("s1").is_none());
    }
}
