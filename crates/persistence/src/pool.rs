//! A small blocking connection pool.
//!
//! Both SQL backends used to keep one connection behind one `Mutex`. A `Pool` with a maximum
//! of one connection behaves the same way (callers queue), so the baseline is unchanged; a
//! larger maximum lets reads and persists run on separate connections. Connections are made
//! lazily, returned on drop, and discarded when `healthy` says they are broken.
//!
//! No caller may hold a connection while asking for a second one. The old single `Mutex`
//! would have deadlocked on that too, so nothing does it today.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::PersistError;

/// How long a request waits for a free connection unless `REFHIR_DB_CHECKOUT_TIMEOUT` says.
pub const DEFAULT_CHECKOUT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a wait for a connection looks whether its client went away.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// How long a statement on a Postgres pool connection may run unless
/// `REFHIR_DB_STATEMENT_TIMEOUT` says. A package install and a migration have no limit.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(300);

/// The longest wait for a free connection: `REFHIR_DB_CHECKOUT_TIMEOUT` in seconds, `0` for no
/// limit, [`DEFAULT_CHECKOUT_TIMEOUT`] when it is not set.
pub fn checkout_timeout() -> Option<Duration> {
    static READ: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *READ.get_or_init(|| seconds_from_env("REFHIR_DB_CHECKOUT_TIMEOUT", DEFAULT_CHECKOUT_TIMEOUT))
}

/// The longest a statement on a pool connection runs: `REFHIR_DB_STATEMENT_TIMEOUT` in seconds,
/// `0` for no limit, [`DEFAULT_STATEMENT_TIMEOUT`] when it is not set.
pub fn statement_timeout() -> Option<Duration> {
    static READ: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *READ.get_or_init(|| seconds_from_env("REFHIR_DB_STATEMENT_TIMEOUT", DEFAULT_STATEMENT_TIMEOUT))
}

fn seconds_from_env(name: &str, default: Duration) -> Option<Duration> {
    let Ok(text) = std::env::var(name) else {
        return Some(default);
    };
    match text.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(seconds) => Some(Duration::from_secs(seconds)),
        Err(_) => {
            tracing::warn!(
                target: "refhir",
                "{name} must be a whole number of seconds, not `{text}`: using {}",
                default.as_secs()
            );
            Some(default)
        }
    }
}

/// Counters a pool keeps. Exposed through `/healthz?verbose=1` and used for the load baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Connections the pool may open at most.
    pub max: u64,
    /// Connections open right now (idle plus checked out).
    pub open: u64,
    /// Connections checked out right now.
    pub in_use: u64,
    /// Highest `in_use` seen.
    pub peak_in_use: u64,
    /// Total checkouts.
    pub acquires: u64,
    /// Checkouts that had to wait for a free connection.
    pub waits: u64,
    /// Total nanoseconds spent waiting for a connection (or for a new one to open).
    pub wait_ns: u64,
}

struct State<T> {
    idle: Vec<T>,
    /// Connections that exist: idle, checked out, or being opened.
    total: usize,
    in_use: usize,
}

type Factory<T> = Box<dyn Fn() -> Result<T, PersistError> + Send + Sync>;
type Health<T> = Box<dyn Fn(&T) -> bool + Send + Sync>;

pub struct Pool<T> {
    state: Mutex<State<T>>,
    available: Condvar,
    max: usize,
    /// Connections `get` leaves for `get_priority`.
    reserved: AtomicUsize,
    /// Longest wait for a connection, in milliseconds. 0 waits for as long as it takes.
    timeout_ms: AtomicU64,
    make: Factory<T>,
    healthy: Health<T>,
    peak: AtomicU64,
    acquires: AtomicU64,
    waits: AtomicU64,
    wait_ns: AtomicU64,
}

impl<T> Pool<T> {
    /// `initial` connections are already open. More are made on demand, up to `max`.
    pub fn new(
        max: usize,
        initial: Vec<T>,
        make: impl Fn() -> Result<T, PersistError> + Send + Sync + 'static,
        healthy: impl Fn(&T) -> bool + Send + Sync + 'static,
    ) -> Self {
        let max = max.max(1).max(initial.len());
        let total = initial.len();
        Self {
            state: Mutex::new(State {
                idle: initial,
                total,
                in_use: 0,
            }),
            available: Condvar::new(),
            max,
            reserved: AtomicUsize::new(0),
            timeout_ms: AtomicU64::new(0),
            make: Box::new(make),
            healthy: Box::new(healthy),
            peak: AtomicU64::new(0),
            acquires: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0),
        }
    }

    /// Fails a checkout that waits longer than `timeout` with `PersistError::Unavailable`. `None`
    /// waits for as long as it takes.
    pub fn set_timeout(&self, timeout: Option<Duration>) {
        let ms = timeout.map_or(0, |timeout| {
            timeout.as_millis().clamp(1, u64::MAX as u128) as u64
        });
        self.timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// Keeps `count` connections for `get_priority`: `get` takes one only while more than `count`
    /// are free. Never all of them, so a pool of one is unchanged.
    pub fn set_reserved(&self, count: usize) {
        self.reserved
            .store(count.min(self.max.saturating_sub(1)), Ordering::Relaxed);
        self.available.notify_all();
    }

    /// Takes a connection, waiting if every one is in use, or every one but those reserved.
    pub fn get(&self) -> Result<PoolGuard<'_, T>, PersistError> {
        self.checkout(self.reserved.load(Ordering::Relaxed), None)
    }

    /// Takes a connection, the reserved ones included.
    pub fn get_priority(&self) -> Result<PoolGuard<'_, T>, PersistError> {
        self.checkout(0, None)
    }

    /// [`Pool::get`], taking the most recently used idle connection that `prefer` accepts, if any.
    pub fn get_preferring(
        &self,
        prefer: &dyn Fn(&T) -> bool,
    ) -> Result<PoolGuard<'_, T>, PersistError> {
        self.checkout(self.reserved.load(Ordering::Relaxed), Some(prefer))
    }

    /// [`Pool::get_priority`], preferring as [`Pool::get_preferring`] does.
    pub fn get_priority_preferring(
        &self,
        prefer: &dyn Fn(&T) -> bool,
    ) -> Result<PoolGuard<'_, T>, PersistError> {
        self.checkout(0, Some(prefer))
    }

    fn checkout(
        &self,
        reserved: usize,
        prefer: Option<&dyn Fn(&T) -> bool>,
    ) -> Result<PoolGuard<'_, T>, PersistError> {
        let started = Instant::now();
        let deadline = match self.timeout_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(started + Duration::from_millis(ms)),
        };
        let mut waited = false;
        let watched = crate::cancel::watched();
        let mut state = self.state.lock().expect("pool");
        loop {
            if watched && crate::cancel::cancelled() {
                return Err(PersistError::Unavailable(crate::cancel::CANCELLED.into()));
            }
            let free = state.in_use + reserved < self.max;
            if free {
                let preferred = prefer.and_then(|prefer| state.idle.iter().rposition(prefer));
                let conn = match preferred {
                    Some(at) => Some(state.idle.remove(at)),
                    None => state.idle.pop(),
                };
                if let Some(conn) = conn {
                    state.in_use += 1;
                    self.note_checkout(state.in_use, waited, started);
                    return Ok(PoolGuard {
                        pool: self,
                        conn: Some(conn),
                        broken: false,
                    });
                }
            }
            if free && state.total < self.max {
                state.total += 1;
                state.in_use += 1;
                drop(state);
                // Opening a connection can take a while, so the pool lock is not held.
                match (self.make)() {
                    Ok(conn) => {
                        self.note_checkout(
                            self.state.lock().expect("pool").in_use,
                            waited,
                            started,
                        );
                        return Ok(PoolGuard {
                            pool: self,
                            conn: Some(conn),
                            broken: false,
                        });
                    }
                    Err(err) => {
                        let mut state = self.state.lock().expect("pool");
                        state.total -= 1;
                        state.in_use -= 1;
                        self.available.notify_all();
                        return Err(err);
                    }
                }
            }
            waited = true;
            state = match (deadline, watched) {
                (None, false) => self.available.wait(state).expect("pool wait"),
                (None, true) => {
                    self.available
                        .wait_timeout(state, CANCEL_POLL)
                        .expect("pool wait")
                        .0
                }
                (Some(deadline), _) => {
                    let now = Instant::now();
                    if now >= deadline {
                        self.waits.fetch_add(1, Ordering::Relaxed);
                        self.wait_ns
                            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        return Err(PersistError::Unavailable(format!(
                            "no database connection was free within {} ms",
                            (deadline - started).as_millis()
                        )));
                    }
                    let left = deadline - now;
                    let slice = if watched { left.min(CANCEL_POLL) } else { left };
                    self.available
                        .wait_timeout(state, slice)
                        .expect("pool wait")
                        .0
                }
            };
        }
    }

    /// `Mutex::lock` shape, so call sites read the same as before the pool: the error type is
    /// the pool's, and `expect` on it is for callers that cannot return one.
    pub fn lock(&self) -> Result<PoolGuard<'_, T>, PersistError> {
        self.get()
    }

    fn note_checkout(&self, in_use: usize, waited: bool, started: Instant) {
        self.acquires.fetch_add(1, Ordering::Relaxed);
        self.peak.fetch_max(in_use as u64, Ordering::Relaxed);
        if waited {
            self.waits.fetch_add(1, Ordering::Relaxed);
            self.wait_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> PoolStats {
        let state = self.state.lock().expect("pool");
        PoolStats {
            max: self.max as u64,
            open: state.total as u64,
            in_use: state.in_use as u64,
            peak_in_use: self.peak.load(Ordering::Relaxed),
            acquires: self.acquires.load(Ordering::Relaxed),
            waits: self.waits.load(Ordering::Relaxed),
            wait_ns: self.wait_ns.load(Ordering::Relaxed),
        }
    }

    fn give_back(&self, conn: T, broken: bool) {
        let keep = !broken && (self.healthy)(&conn);
        let mut state = self.state.lock().expect("pool");
        state.in_use -= 1;
        if keep {
            state.idle.push(conn);
        } else {
            state.total -= 1;
        }
        // Every waiter looks: one that may not take a reserved connection must not swallow the
        // wake-up of one that may.
        if self.reserved.load(Ordering::Relaxed) > 0 {
            self.available.notify_all();
        } else {
            self.available.notify_one();
        }
    }
}

/// A checked-out connection. Dereferences to the connection and returns it on drop.
pub struct PoolGuard<'a, T> {
    pool: &'a Pool<T>,
    conn: Option<T>,
    broken: bool,
}

impl<T> PoolGuard<'_, T> {
    /// Drop this connection instead of returning it, after an error that may have left it
    /// in an unknown state.
    pub fn discard(&mut self) {
        self.broken = true;
    }
}

impl<T> Deref for PoolGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.conn.as_ref().expect("connection")
    }
}

impl<T> DerefMut for PoolGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.conn.as_mut().expect("connection")
    }
}

impl<T> Drop for PoolGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.give_back(conn, self.broken);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::time::Duration;

    fn counter_pool(max: usize) -> (Arc<Pool<usize>>, Arc<AtomicUsize>) {
        let made = Arc::new(AtomicUsize::new(0));
        let seen = made.clone();
        let pool = Pool::new(
            max,
            Vec::new(),
            move || Ok(seen.fetch_add(1, Ordering::SeqCst)),
            |_| true,
        );
        (Arc::new(pool), made)
    }

    #[test]
    fn opens_lazily_and_reuses() {
        let (pool, made) = counter_pool(4);
        {
            let first = pool.get().unwrap();
            assert_eq!(*first, 0);
        }
        let again = pool.get().unwrap();
        assert_eq!(
            *again, 0,
            "an idle connection is reused before opening another"
        );
        let other = pool.get().unwrap();
        assert_eq!(*other, 1);
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(pool.stats().in_use, 2);
    }

    #[test]
    fn a_pool_of_one_makes_callers_queue() {
        let (pool, _) = counter_pool(1);
        let held = pool.get().unwrap();
        let waiter = {
            let pool = pool.clone();
            std::thread::spawn(move || {
                let guard = pool.get().unwrap();
                *guard
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(held);
        assert_eq!(waiter.join().unwrap(), 0);
        let stats = pool.stats();
        assert_eq!(stats.waits, 1);
        assert!(stats.wait_ns > 0);
        assert_eq!(stats.peak_in_use, 1);
    }

    #[test]
    fn broken_connections_are_dropped_and_replaced() {
        let (pool, made) = counter_pool(1);
        {
            let mut guard = pool.get().unwrap();
            guard.discard();
        }
        assert_eq!(pool.stats().open, 0);
        let replacement = pool.get().unwrap();
        assert_eq!(*replacement, 1);
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_checkout_that_waits_too_long_fails_and_says_the_database_is_unavailable() {
        let (pool, _) = counter_pool(1);
        pool.set_timeout(Some(Duration::from_millis(50)));
        let held = pool.get().unwrap();
        let started = Instant::now();
        let err = match pool.get() {
            Ok(_) => panic!("a second connection from a pool of one"),
            Err(err) => err,
        };
        assert!(matches!(err, PersistError::Unavailable(_)), "{err}");
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held);
        assert!(pool.get().is_ok());
    }

    #[test]
    fn a_reserved_connection_is_left_for_priority_checkouts() {
        let (pool, _) = counter_pool(2);
        pool.set_reserved(1);
        pool.set_timeout(Some(Duration::from_millis(30)));
        let read = pool.get().unwrap();
        assert!(pool.get().is_err(), "the last connection is reserved");
        let write = pool.get_priority().unwrap();
        drop(read);
        assert!(pool.get().is_err(), "one free is the one reserved");
        drop(write);
        assert!(pool.get().is_ok());
        // A pool of one has nothing to reserve.
        let (single, _) = counter_pool(1);
        single.set_reserved(1);
        assert!(single.get().is_ok());
    }

    #[test]
    fn a_preferred_idle_connection_is_taken_before_the_newest() {
        let (pool, _) = counter_pool(3);
        let held: Vec<_> = (0..3).map(|_| pool.get().unwrap()).collect();
        drop(held);
        let first = pool.get_preferring(&|conn| *conn == 0).unwrap();
        let second = pool.get_priority_preferring(&|conn| *conn == 1).unwrap();
        let newest = pool.get_preferring(&|_| false).unwrap();
        assert_eq!((*first, *second, *newest), (0, 1, 2));
    }

    #[test]
    fn a_failed_open_frees_its_slot() {
        let pool: Pool<u8> = Pool::new(
            1,
            Vec::new(),
            || Err(PersistError::Definite("down".into())),
            |_| true,
        );
        assert!(pool.get().is_err());
        assert_eq!(pool.stats().open, 0);
        assert!(pool.get().is_err(), "the slot was released, not leaked");
    }

    #[test]
    fn a_cancelled_wait_stops_before_its_timeout() {
        let (pool, _) = counter_pool(1);
        let held = pool.get().unwrap();
        let cancel = crate::cancel::Cancel::new();
        let waiter = {
            let (pool, cancel) = (pool.clone(), cancel.clone());
            std::thread::spawn(move || {
                let started = Instant::now();
                let result = cancel.within(|| pool.get().map(|_| ()));
                (result, started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        cancel.cancel();
        let (result, waited) = waiter.join().unwrap();
        match result {
            Err(PersistError::Unavailable(message)) => {
                assert_eq!(message, crate::cancel::CANCELLED)
            }
            other => panic!("expected a cancelled wait, got {other:?}"),
        }
        assert!(waited < Duration::from_secs(5), "waited {waited:?}");
        drop(held);
        assert!(pool.get().is_ok(), "the pool still serves the next caller");
    }
}
