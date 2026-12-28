//! What each caller has used, and whether they have used their share.
//!
//! Every request adds to two things. The first is a pending set of counters per (day, caller,
//! class) that the flusher writes to the database in one batch, so the hot path never touches
//! the database. The second is the caller's *window*: running totals for today and this month
//! that a quota is checked against. A window is read from the database the first time a caller
//! is seen and again every refresh interval, which is how a server learns what the others
//! sharing the database have counted. In between, a quota is enforced on what this server
//! knows, so with several servers a caller can overshoot by about what the others served in
//! one interval.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refhir_persistence::{GovernanceStore, UsageCounters, UsageFilter, UsageKey, UsageRow};

use super::civil;
use super::classify::Class;
use super::config::QuotaLimits;

/// Totals a quota is measured in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub requests: u64,
    pub writes: u64,
    pub bytes: u64,
}

impl Totals {
    pub(super) fn add(&mut self, other: Totals) {
        self.requests = self.requests.saturating_add(other.requests);
        self.writes = self.writes.saturating_add(other.writes);
        self.bytes = self.bytes.saturating_add(other.bytes);
    }

    pub(super) fn less(self, other: Totals) -> Totals {
        Totals {
            requests: self.requests.saturating_sub(other.requests),
            writes: self.writes.saturating_sub(other.writes),
            bytes: self.bytes.saturating_sub(other.bytes),
        }
    }

    /// What `units` requests of `class` add to a quota, before their bytes are known.
    pub(super) fn requests_of(class: Class, units: u64) -> Totals {
        if !class.counts_toward_quota() {
            return Totals::default();
        }
        Totals {
            requests: units,
            writes: if class.is_write() { units } else { 0 },
            bytes: 0,
        }
    }

    /// What `counters` for one class add to a quota.
    fn of(class: Option<Class>, counters: &UsageCounters) -> Totals {
        if !class.is_none_or(Class::counts_toward_quota) {
            return Totals::default();
        }
        Totals {
            requests: counters.requests,
            writes: if class.is_some_and(Class::is_write) {
                counters.requests
            } else {
                0
            },
            bytes: counters.bytes_in.saturating_add(counters.bytes_out),
        }
    }
}

struct Window {
    day: u32,
    month_start: u32,
    today: Totals,
    month: Totals,
    loaded_at: Instant,
    /// A background read of the database is under way.
    refreshing: bool,
}

/// One request, as the meter sees it.
pub struct Observation<'a> {
    pub principal: &'a Arc<str>,
    pub class: Class,
    /// How many requests it counts as.
    pub units: u64,
    /// What was already added to the window when it was admitted.
    pub reserved: Totals,
    pub status: u16,
    /// Turned away by a rate limit or a quota.
    pub throttled: bool,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub elapsed: Duration,
}

/// A quota that has been used up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breach {
    pub what: &'static str,
    pub limit: u64,
    pub used: u64,
    /// When the quota starts again, in Unix milliseconds.
    pub resets_ms: u64,
}

type PendingKey = (u32, Class, Arc<str>);

#[derive(Default)]
struct State {
    pending: HashMap<PendingKey, UsageCounters>,
    windows: HashMap<Arc<str>, Window>,
}

#[derive(Default)]
pub struct Meter {
    state: Arc<Mutex<State>>,
}

impl Meter {
    pub fn record(&self, observation: &Observation<'_>, now_ms: u64) {
        let day = civil::day_of(now_ms);
        let served = !observation.throttled;
        let counters = UsageCounters {
            requests: if served { observation.units.max(1) } else { 0 },
            client_errors: u64::from(served && (400..500).contains(&observation.status)),
            server_errors: u64::from(observation.status >= 500),
            throttled: u64::from(observation.throttled),
            // A request that was turned away moved no data that anyone was served: its declared
            // length is a claim, its body was never read, and a data quota is not spent on it.
            bytes_in: if served { observation.bytes_in } else { 0 },
            bytes_out: if served { observation.bytes_out } else { 0 },
            duration_ms: u64::try_from(observation.elapsed.as_millis()).unwrap_or(u64::MAX),
        };
        let mut state = self.state.lock().expect("meter");
        let key = (day, observation.class, observation.principal.clone());
        match state.pending.get_mut(&key) {
            Some(pending) => pending.add(&counters),
            None => {
                state.pending.insert(key, counters);
            }
        }
        if let Some(window) = state.windows.get_mut(&**observation.principal) {
            roll(window, day);
            let actual = Totals::of(Some(observation.class), &counters);
            let added = actual.less(observation.reserved);
            let over = observation.reserved.less(actual);
            window.today = window.today.less(over);
            window.month = window.month.less(over);
            window.today.add(added);
            window.month.add(added);
        }
    }

    /// Add `totals` to `principal`'s window now, before the request is served, so that requests
    /// running at once cannot all pass the same check.
    pub fn reserve(&self, principal: &str, totals: Totals, now_ms: u64) {
        let day = civil::day_of(now_ms);
        let mut state = self.state.lock().expect("meter");
        if let Some(window) = state.windows.get_mut(principal) {
            roll(window, day);
            window.today.add(totals);
            window.month.add(totals);
        }
    }

    /// Take what has not been written yet.
    pub fn take_pending(&self) -> Vec<UsageRow> {
        std::mem::take(&mut self.state.lock().expect("meter").pending)
            .into_iter()
            .map(|((day, class, principal), counters)| UsageRow {
                key: UsageKey {
                    day,
                    principal: principal.to_string(),
                    class: class.name().to_string(),
                },
                counters,
            })
            .collect()
    }

    /// Put back what could not be written, to be written with the next batch.
    pub fn restore(&self, rows: Vec<UsageRow>) {
        let mut state = self.state.lock().expect("meter");
        for row in rows {
            let Some(class) = Class::parse(&row.key.class) else {
                continue;
            };
            state
                .pending
                .entry((row.key.day, class, row.key.principal.into()))
                .or_default()
                .add(&row.counters);
        }
    }

    /// Whether `principal`'s window must be read from the database now, and if so, claim the
    /// read: concurrent requests of a caller seen for the first time then do one read, not one
    /// each. `Some(true)` is a caller seen for the first time, whose request waits for the read.
    fn claim_load(&self, principal: &str, now_ms: u64, refresh: Duration) -> Option<bool> {
        let day = civil::day_of(now_ms);
        let month_start = civil::month_start(day);
        let mut state = self.state.lock().expect("meter");
        match state.windows.get_mut(principal) {
            Some(window)
                if window.refreshing
                    || (window.loaded_at.elapsed() < refresh
                        && window.day == day
                        && window.month_start == month_start) =>
            {
                roll(window, day);
                None
            }
            Some(window) => {
                roll(window, day);
                window.loaded_at = Instant::now();
                window.refreshing = true;
                Some(false)
            }
            None => {
                state.windows.insert(
                    principal.into(),
                    Window {
                        day,
                        month_start,
                        today: Totals::default(),
                        month: Totals::default(),
                        loaded_at: Instant::now(),
                        refreshing: true,
                    },
                );
                Some(true)
            }
        }
    }

    /// Bring `principal`'s totals up to date if they are older than `refresh`. A caller seen for
    /// the first time waits for the read; after that the read runs in the background and the
    /// quota is enforced on what this server knows meanwhile. A database that cannot be read
    /// leaves the quota enforced on what this server has counted itself, rather than refusing
    /// everyone because of it.
    pub async fn ensure_loaded(
        &self,
        store: &Arc<dyn GovernanceStore>,
        principal: &Arc<str>,
        now_ms: u64,
        refresh: Duration,
    ) {
        let Some(first) = self.claim_load(principal, now_ms, refresh) else {
            return;
        };
        let read = load(self.state.clone(), store.clone(), principal.clone(), now_ms);
        if first {
            read.await;
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(read);
        }
    }

    /// The quota that one more request of `class` by `principal` would run past, if any.
    /// Where several are used up, the one that lasts longest is reported, since waiting for a
    /// sooner one would not help.
    pub fn check(
        &self,
        principal: &str,
        limits: &QuotaLimits,
        class: Class,
        now_ms: u64,
    ) -> Option<Breach> {
        let one = Totals {
            requests: 1,
            writes: u64::from(class.is_write()),
            bytes: 0,
        };
        self.check_more(principal, limits, class, one, now_ms)
    }

    /// The quota that `more` would run past, if any.
    pub fn check_more(
        &self,
        principal: &str,
        limits: &QuotaLimits,
        class: Class,
        more: Totals,
        now_ms: u64,
    ) -> Option<Breach> {
        let state = self.state.lock().expect("meter");
        let window = state.windows.get(principal)?;
        let day = civil::day_of(now_ms);
        let (today, month) = if window.day == day && window.month_start == civil::month_start(day) {
            (window.today, window.month)
        } else {
            (Totals::default(), Totals::default())
        };
        drop(state);
        let day_end = civil::day_start_ms(day + 1);
        let month_end = civil::day_start_ms(civil::next_month_start(day));
        let mut breaches = Vec::new();
        let mut test =
            |what: &'static str, limit: Option<u64>, used: u64, adding: u64, resets_ms: u64| {
                if let Some(limit) = limit.filter(|limit| *limit > 0) {
                    if used.saturating_add(adding.max(1)) > limit {
                        breaches.push(Breach {
                            what,
                            limit,
                            used,
                            resets_ms,
                        });
                    }
                }
            };
        if more.requests > 0 {
            test(
                "daily request quota",
                limits.requests_per_day,
                today.requests,
                more.requests,
                day_end,
            );
            test(
                "monthly request quota",
                limits.requests_per_month,
                month.requests,
                more.requests,
                month_end,
            );
        }
        // Bytes are known only once the request is served: a quota used up refuses the next.
        test(
            "daily data quota",
            limits.bytes_per_day,
            today.bytes,
            1,
            day_end,
        );
        test(
            "monthly data quota",
            limits.bytes_per_month,
            month.bytes,
            1,
            month_end,
        );
        if class.is_write() && more.writes > 0 {
            test(
                "daily write quota",
                limits.writes_per_day,
                today.writes,
                more.writes,
                day_end,
            );
            test(
                "monthly write quota",
                limits.writes_per_month,
                month.writes,
                more.writes,
                month_end,
            );
        }
        breaches.into_iter().max_by_key(|breach| breach.resets_ms)
    }

    /// Forget windows that have not been looked at for a while.
    pub fn sweep(&self, idle: Duration) {
        self.state
            .lock()
            .expect("meter")
            .windows
            .retain(|_, window| window.loaded_at.elapsed() < idle);
    }

    /// The totals this server holds for `principal`: today and this month.
    #[cfg(test)]
    fn totals(&self, principal: &str) -> Option<(Totals, Totals)> {
        self.state
            .lock()
            .expect("meter")
            .windows
            .get(principal)
            .map(|window| (window.today, window.month))
    }
}

/// Read `principal`'s totals from the database and install them.
async fn load(
    state: Arc<Mutex<State>>,
    store: Arc<dyn GovernanceStore>,
    principal: Arc<str>,
    now_ms: u64,
) {
    let day = civil::day_of(now_ms);
    let filter = UsageFilter {
        principal: Some(principal.to_string()),
        from_day: Some(civil::month_start(day)),
        to_day: Some(day),
        limit: 10_000,
    };
    let read = tokio::task::spawn_blocking(move || store.usage_query(&filter)).await;
    match read {
        Ok(Ok(rows)) => install(&state, &principal, &rows, now_ms),
        Ok(Err(err)) => tracing::warn!(
            principal = &*principal,
            error = %err,
            "could not read usage for a quota; enforcing it on what this server has counted"
        ),
        Err(_) => tracing::warn!(principal = &*principal, "usage read for a quota stopped"),
    }
    if let Some(window) = state.lock().expect("meter").windows.get_mut(&*principal) {
        window.refreshing = false;
    }
}

/// Replace a window's totals with what the database holds plus what is waiting to be written
/// here.
fn install(state: &Mutex<State>, principal: &Arc<str>, rows: &[UsageRow], now_ms: u64) {
    let day = civil::day_of(now_ms);
    let month_start = civil::month_start(day);
    let mut today = Totals::default();
    let mut month = Totals::default();
    let mut count = |key_day: u32, class: Option<Class>, counters: &UsageCounters| {
        if key_day < month_start || key_day > day {
            return;
        }
        let totals = Totals::of(class, counters);
        month.add(totals);
        if key_day == day {
            today.add(totals);
        }
    };
    for row in rows.iter().filter(|row| *row.key.principal == **principal) {
        count(row.key.day, Class::parse(&row.key.class), &row.counters);
    }
    let mut state = state.lock().expect("meter");
    for ((key_day, class, key_principal), counters) in state.pending.iter() {
        if key_principal == principal {
            count(*key_day, Some(*class), counters);
        }
    }
    let window = state
        .windows
        .entry(principal.clone())
        .or_insert_with(|| Window {
            day,
            month_start,
            today,
            month,
            loaded_at: Instant::now(),
            refreshing: false,
        });
    window.day = day;
    window.month_start = month_start;
    window.today = today;
    window.month = month;
    window.loaded_at = Instant::now();
}

/// Start a new day, and a new month where the day starts one, with nothing counted in it yet.
fn roll(window: &mut Window, day: u32) {
    if window.day == day {
        return;
    }
    window.day = day;
    window.today = Totals::default();
    let month_start = civil::month_start(day);
    if window.month_start != month_start {
        window.month_start = month_start;
        window.month = Totals::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_persistence::MemoryGovernanceStore;

    const DAY_MS: u64 = 86_400_000;
    /// 2026-10-12T00:00:00Z
    const OCT_12: u64 = 20_738 * DAY_MS;

    fn served(principal: &'static str, class: Class, bytes: u64) -> Observation<'static> {
        let principal: &'static Arc<str> = Box::leak(Box::new(Arc::from(principal)));
        Observation {
            principal,
            class,
            units: 1,
            reserved: Totals::default(),
            status: 200,
            throttled: false,
            bytes_in: bytes,
            bytes_out: bytes,
            elapsed: Duration::from_millis(5),
        }
    }

    fn store() -> Arc<dyn GovernanceStore> {
        Arc::new(MemoryGovernanceStore::default())
    }

    #[test]
    fn requests_are_counted_by_day_caller_and_class() {
        let meter = Meter::default();
        meter.record(&served("client:a", Class::Read, 10), OCT_12);
        meter.record(&served("client:a", Class::Read, 10), OCT_12 + 1);
        meter.record(&served("client:a", Class::Write, 1), OCT_12);
        meter.record(
            &Observation {
                status: 404,
                ..served("client:a", Class::Read, 0)
            },
            OCT_12,
        );
        meter.record(
            &Observation {
                status: 500,
                ..served("client:a", Class::Search, 0)
            },
            OCT_12 + DAY_MS,
        );
        meter.record(
            &Observation {
                status: 429,
                throttled: true,
                // Declared, and never read: not counted as data moved.
                ..served("client:a", Class::Read, 500)
            },
            OCT_12,
        );
        let mut rows = meter.take_pending();
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        let find = |day: u32, class: &str| {
            rows.iter()
                .find(|row| row.key.day == day && row.key.class == class)
                .map(|row| row.counters)
                .unwrap()
        };
        let read = find(20_738, "read");
        assert_eq!(
            (
                read.requests,
                read.client_errors,
                read.throttled,
                read.bytes_in,
                read.bytes_out
            ),
            (3, 1, 1, 20, 20),
            "a throttled request is not a request, and not a client error"
        );
        assert_eq!(find(20_738, "write").requests, 1);
        assert_eq!(
            find(20_739, "search").server_errors,
            1,
            "the next day is its own row"
        );
        assert_eq!(rows.len(), 3);
        assert!(meter.take_pending().is_empty(), "taken once");
    }

    #[test]
    fn rows_that_could_not_be_written_are_added_back() {
        let meter = Meter::default();
        meter.record(&served("client:a", Class::Read, 1), OCT_12);
        let first = meter.take_pending();
        meter.record(&served("client:a", Class::Read, 1), OCT_12);
        meter.restore(first);
        let rows = meter.take_pending();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].counters.requests, 2);
    }

    #[tokio::test]
    async fn a_callers_totals_are_read_once_and_then_kept_current() {
        let backend = store();
        backend
            .usage_add(&[
                UsageRow {
                    key: UsageKey {
                        day: 20_738,
                        principal: "client:a".into(),
                        class: "read".into(),
                    },
                    counters: UsageCounters {
                        requests: 40,
                        bytes_in: 5,
                        bytes_out: 5,
                        ..Default::default()
                    },
                },
                UsageRow {
                    key: UsageKey {
                        day: 20_738,
                        principal: "client:a".into(),
                        class: "write".into(),
                    },
                    counters: UsageCounters {
                        requests: 4,
                        ..Default::default()
                    },
                },
                // Earlier in the month: in the month's total, not today's.
                UsageRow {
                    key: UsageKey {
                        day: 20_730,
                        principal: "client:a".into(),
                        class: "read".into(),
                    },
                    counters: UsageCounters {
                        requests: 100,
                        ..Default::default()
                    },
                },
                // Last month, and another caller, and a class that is not metered.
                UsageRow {
                    key: UsageKey {
                        day: 20_700,
                        principal: "client:a".into(),
                        class: "read".into(),
                    },
                    counters: UsageCounters {
                        requests: 9_999,
                        ..Default::default()
                    },
                },
                UsageRow {
                    key: UsageKey {
                        day: 20_738,
                        principal: "client:b".into(),
                        class: "read".into(),
                    },
                    counters: UsageCounters {
                        requests: 7_777,
                        ..Default::default()
                    },
                },
                UsageRow {
                    key: UsageKey {
                        day: 20_738,
                        principal: "client:a".into(),
                        class: "discovery".into(),
                    },
                    counters: UsageCounters {
                        requests: 500,
                        ..Default::default()
                    },
                },
            ])
            .unwrap();
        let meter = Meter::default();
        let refresh = Duration::from_secs(30);
        // Counted here but not written yet: it is part of the total too.
        meter.record(&served("client:a", Class::Read, 0), OCT_12);
        meter
            .ensure_loaded(&backend, &Arc::from("client:a"), OCT_12, refresh)
            .await;
        let (today, month) = meter.totals("client:a").unwrap();
        assert_eq!(
            (today.requests, today.writes, today.bytes),
            (45, 4, 10),
            "44 stored + 1 waiting; the write is among the requests"
        );
        assert_eq!(month.requests, 145);
        // Fresh: not read again, and what is counted adds to it.
        backend.usage_add(&[]).unwrap();
        meter.record(&served("client:a", Class::Write, 0), OCT_12);
        meter
            .ensure_loaded(&backend, &Arc::from("client:a"), OCT_12, refresh)
            .await;
        let (today, _) = meter.totals("client:a").unwrap();
        assert_eq!((today.requests, today.writes), (46, 5));
        // The next day starts empty, and the month carries on.
        meter
            .ensure_loaded(&backend, &Arc::from("client:a"), OCT_12 + DAY_MS, refresh)
            .await;
        let (today, month) = meter.totals("client:a").unwrap();
        assert_eq!(today.requests, 0);
        assert_eq!(month.requests, 146);
    }

    #[test]
    fn a_quota_is_used_up_when_the_total_reaches_it() {
        let meter = Meter::default();
        let limits = QuotaLimits {
            requests_per_day: Some(3),
            writes_per_day: Some(1),
            bytes_per_month: Some(100),
            ..QuotaLimits::default()
        };
        // A caller the meter has not read yet has nothing to be checked against.
        assert_eq!(meter.check("client:a", &limits, Class::Read, OCT_12), None);
        assert_eq!(
            meter.claim_load("client:a", OCT_12, Duration::from_secs(30)),
            Some(true)
        );
        assert_eq!(
            meter.claim_load("client:a", OCT_12, Duration::from_secs(30)),
            None,
            "claimed once"
        );
        for _ in 0..2 {
            meter.record(&served("client:a", Class::Read, 0), OCT_12);
        }
        assert_eq!(meter.check("client:a", &limits, Class::Read, OCT_12), None);
        meter.record(&served("client:a", Class::Read, 0), OCT_12);
        let breach = meter
            .check("client:a", &limits, Class::Read, OCT_12)
            .unwrap();
        assert_eq!(
            breach,
            Breach {
                what: "daily request quota",
                limit: 3,
                used: 3,
                resets_ms: OCT_12 + DAY_MS,
            }
        );
        // Tomorrow the day's quota is new, though the month's is not.
        assert_eq!(
            meter.check("client:a", &limits, Class::Read, OCT_12 + DAY_MS),
            None
        );
    }

    #[test]
    fn the_write_quota_applies_to_writes_only_and_the_longest_reset_is_reported() {
        let meter = Meter::default();
        let limits = QuotaLimits {
            writes_per_day: Some(1),
            requests_per_month: Some(2),
            ..QuotaLimits::default()
        };
        assert_eq!(
            meter.claim_load("client:a", OCT_12, Duration::from_secs(30)),
            Some(true)
        );
        meter.record(&served("client:a", Class::Write, 0), OCT_12);
        assert_eq!(
            meter.check("client:a", &limits, Class::Read, OCT_12),
            None,
            "a read is not stopped by the write quota"
        );
        let breach = meter
            .check("client:a", &limits, Class::Write, OCT_12)
            .unwrap();
        assert_eq!(
            (breach.what, breach.resets_ms),
            ("daily write quota", OCT_12 + DAY_MS)
        );
        meter.record(&served("client:a", Class::Read, 0), OCT_12);
        // Now the month's request quota is used up too, and waiting for the day would not help.
        let breach = meter
            .check("client:a", &limits, Class::Write, OCT_12)
            .unwrap();
        assert_eq!(breach.what, "monthly request quota");
        assert_eq!(breach.resets_ms, 20_758 * DAY_MS, "2026-11-01");
    }

    #[test]
    fn discovery_auth_and_admin_requests_use_no_quota() {
        let meter = Meter::default();
        let limits = QuotaLimits {
            requests_per_day: Some(1),
            ..QuotaLimits::default()
        };
        assert_eq!(
            meter.claim_load("client:a", OCT_12, Duration::from_secs(30)),
            Some(true)
        );
        for class in [Class::Discovery, Class::Auth, Class::Admin] {
            meter.record(&served("client:a", class, 0), OCT_12);
        }
        assert_eq!(meter.check("client:a", &limits, Class::Read, OCT_12), None);
        meter.record(&served("client:a", Class::Read, 0), OCT_12);
        assert!(meter
            .check("client:a", &limits, Class::Read, OCT_12)
            .is_some());
    }
}
