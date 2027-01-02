//! The writer lease: one process at a time may write.
//!
//! The lease is a session-level advisory lock on a dedicated connection that is never part of
//! the pool, plus an epoch in `persistence_globals`. The lock keeps a second writer out. The
//! epoch covers the case the lock cannot: a paused primary whose session was dropped by the
//! server wakes up after a successor took over, still believing it is the writer. Every write
//! reads the epoch inside its own transaction and fails with `Fenced` if it is not the
//! holder's.
//!
//! Do not reuse the key of the schema-setup lock in `connect_with`. That one is
//! transaction-scoped and short; this one lives as long as the process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use postgres::error::SqlState;
use postgres::{Client, GenericClient, Transaction};
use refhir_persistence::{Lease, PersistError, PersistenceGlobalKey};

use crate::scope::Scope;
use crate::{definite, Conn, ErrorText};

/// Keepalive settings for a lease session. It idles between keepalive statements, so a link that
/// a NAT, a load balancer, or a failover dropped without a reset must be noticed in about a minute,
/// and not after the kernel's retransmission timeout of about fifteen minutes. The server sends its
/// own probes, so it ends the session, and frees the lock, on the same schedule.
pub(crate) const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const KEEPALIVE_COUNT: u32 = 3;
pub(crate) const USER_TIMEOUT: Duration = Duration::from_secs(30);

/// A connection to hold a writer lease on, with keepalives on both ends of the link.
fn connect_session(url: &str) -> Result<Client, PersistError> {
    let mut client = crate::connect_client_tuned(url, |config| {
        config
            .keepalives(true)
            .keepalives_idle(KEEPALIVE_IDLE)
            .keepalives_interval(KEEPALIVE_INTERVAL)
            .keepalives_retries(KEEPALIVE_COUNT)
            .tcp_user_timeout(USER_TIMEOUT);
    })?;
    client
        .batch_execute(&session_settings())
        .map_err(definite)?;
    Ok(client)
}

/// The server's side: its keepalives and its user timeout, and a statement limit so a keepalive
/// that hangs fails instead of blocking.
fn session_settings() -> String {
    format!(
        "SET statement_timeout = '5s'; \
         SET tcp_keepalives_idle = {}; SET tcp_keepalives_interval = {}; \
         SET tcp_keepalives_count = {}; SET tcp_user_timeout = {}",
        KEEPALIVE_IDLE.as_secs(),
        KEEPALIVE_INTERVAL.as_secs(),
        KEEPALIVE_COUNT,
        USER_TIMEOUT.as_millis()
    )
}

/// `pg_try_advisory_lock` key for the writer lease of a database in the classic layout.
const LEASE_KEY: i64 = 0x7265_6668_6972_0001;

/// First half of the two-part `pg_try_advisory_lock(namespace, tenant)` key a tenant's lease uses.
/// Postgres keeps the two-integer and the single-bigint advisory lock spaces apart, so no tenant id
/// can collide with `LEASE_KEY` or the migration and audit locks, and the registry hands out each
/// id once, so no two tenants collide with each other.
pub(crate) const LEASE_NAMESPACE: i32 = 0x7265_6668;

/// How often the lease connection checks that it still holds the lease.
const KEEPALIVE: Duration = Duration::from_secs(2);

/// How many times a process whose lease session failed opens another to take its leases back
/// before it gives up and exits, [`KEEPALIVE`] apart.
const REOPEN_ATTEMPTS: u32 = 5;

/// A statement Postgres canceled (its `statement_timeout` ran out: a database too busy to answer
/// in time, or a lock someone holds on `persistence_globals`) on a session that is still open. The
/// session, and every advisory lock it holds, are still there: nobody else can have taken the
/// lease, so the check is simply tried again on the next tick.
fn canceled_on_open_session(client: &Client, err: &postgres::Error) -> bool {
    !client.is_closed() && err.code() == Some(&SqlState::QUERY_CANCELED)
}

/// What a process that serves many tenants is told when it loses one tenant's lease.
pub(crate) type LostHook = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
pub(crate) struct LeaseState {
    /// Whose lease: the whole database's (classic) or one tenant's.
    scope: Scope,
    /// 0 until a lease is taken. Writes are fenced against it once it is non-zero.
    epoch: AtomicU64,
    /// Asks the keepalive thread to drop its connection, which releases the lock.
    release: Arc<AtomicBool>,
    /// The session that holds this lease with the leases of the other tenants of the process,
    /// when it serves many. `None` holds it on a connection of its own.
    hub: Option<Arc<LeaseHub>>,
    /// Set when the lease was lost while the process goes on serving other tenants.
    lost: AtomicBool,
    /// Called once when that happens.
    on_lost: Mutex<Option<LostHook>>,
}

impl LeaseState {
    pub(crate) fn new(scope: Scope) -> Self {
        Self {
            scope,
            ..Self::default()
        }
    }

    pub(crate) fn on_hub(scope: Scope, hub: Arc<LeaseHub>) -> Self {
        Self {
            scope,
            hub: Some(hub),
            ..Self::default()
        }
    }

    /// Whether the lease was lost (only a lease held on a shared session can be: a process that
    /// holds its own exits instead).
    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    pub(crate) fn set_on_lost(&self, hook: LostHook) {
        *self.on_lost.lock().unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    fn mark_lost(&self, reason: &str) {
        if self.lost.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::error!(target: "refhir", "writer lease lost: {reason}");
        if let Some(hook) = self
            .on_lost
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            hook(reason);
        }
    }

    pub(crate) fn epoch(&self) -> Option<u64> {
        match self.epoch.load(Ordering::SeqCst) {
            0 => None,
            epoch => Some(epoch),
        }
    }

    pub(crate) fn acquire(self: &Arc<Self>, url: &str) -> Result<Lease, PersistError> {
        if let Some(epoch) = self.epoch() {
            return Ok(Lease::Held { epoch });
        }
        if let (Some(hub), Scope::Tenant(id)) = (&self.hub, self.scope) {
            let Some(epoch) = hub.acquire(id, Arc::downgrade(self))? else {
                return Ok(Lease::Busy);
            };
            self.epoch.store(epoch, Ordering::SeqCst);
            tracing::info!(target: "refhir", epoch, tenant = id, "writer lease acquired");
            return Ok(Lease::Held { epoch });
        }
        // A `Conn`, so that giving it up (when another process holds the lease) closes it on a
        // thread of its own: dropping a bare `Client` blocks on a runtime, which a thread that
        // belongs to another runtime may not do.
        let mut client = Conn::new(connect_session(url)?);
        crate::set_tenant(&mut client, self.scope)?;
        let got: bool = match self.scope {
            Scope::Classic => client.query_one("SELECT pg_try_advisory_lock($1)", &[&LEASE_KEY]),
            Scope::Tenant(id) => client.query_one(
                "SELECT pg_try_advisory_lock($1, $2)",
                &[&LEASE_NAMESPACE, &id],
            ),
        }
        .map_err(definite)?
        .get(0);
        if !got {
            return Ok(Lease::Busy);
        }
        let scope = self.scope;
        let epoch = bump_epoch(&mut *client, scope)?;
        self.release.store(false, Ordering::SeqCst);
        self.epoch.store(epoch, Ordering::SeqCst);
        let release = self.release.clone();
        std::thread::Builder::new()
            .name("refhir-lease".into())
            .spawn(move || keepalive(client, scope, epoch, release))
            .map_err(|err| PersistError::Definite(format!("lease thread: {err}")))?;
        tracing::info!(target: "refhir", epoch, "writer lease acquired");
        Ok(Lease::Held { epoch })
    }

    /// Drops the lease connection, which releases the lock. For tests and orderly shutdown, and
    /// for a process that stops serving one of its tenants.
    pub(crate) fn release(&self) {
        if let (Some(hub), Scope::Tenant(id)) = (&self.hub, self.scope) {
            if self.epoch().is_some() {
                hub.release(id);
            }
            return;
        }
        self.release.store(true, Ordering::SeqCst);
    }
}

/// Takes the next writer epoch for `scope`, on the connection that holds its lease.
fn bump_epoch(client: &mut impl GenericClient, scope: Scope) -> Result<u64, PersistError> {
    let key = PersistenceGlobalKey::WriterEpoch.as_str();
    let text: String = client
        .query_one(
            &format!(
                "INSERT INTO persistence_globals ({}key, json_value) VALUES ({}$1, '1')
                 ON CONFLICT {} DO UPDATE
                 SET json_value = (persistence_globals.json_value::bigint + 1)::text
                 RETURNING json_value",
                scope.cols(),
                scope.vals(),
                scope.conflict("key")
            ),
            &[&key],
        )
        .map_err(definite)?
        .get(0);
    text.parse()
        .map_err(|_| PersistError::Definite(format!("bad writer epoch {text:?}")))
}

/// One session that holds the writer leases of every tenant a process serves.
///
/// A lease is an advisory lock that lives as long as the session that took it, and one session can
/// hold any number of them, so a process that serves many tenants holds them all on one connection
/// instead of one each. One thread checks every held tenant's epoch, as the keepalive of a single
/// lease does. A tenant whose epoch moved (another process took it over) is lost alone: its writes
/// are already fenced by the epoch, and the process is told so it stops serving it. A session that
/// fails loses every lease at once, which the process cannot tell from another having taken them,
/// so it exits, as a process that holds one lease does.
pub struct LeaseHub {
    url: Arc<str>,
    session: Mutex<Option<Conn>>,
    held: Mutex<HashMap<i32, Held>>,
    running: AtomicBool,
}

struct Held {
    epoch: u64,
    state: Weak<LeaseState>,
}

impl LeaseHub {
    pub(crate) fn new(url: Arc<str>) -> Arc<Self> {
        Arc::new(Self {
            url,
            session: Mutex::new(None),
            held: Mutex::new(HashMap::new()),
            running: AtomicBool::new(false),
        })
    }

    /// The tenant ids whose lease this process holds.
    #[cfg(test)]
    pub(crate) fn held(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Tries to take tenant `id`'s lease: its new epoch, or `None` when another process holds it.
    fn acquire(
        self: &Arc<Self>,
        id: i32,
        state: Weak<LeaseState>,
    ) -> Result<Option<u64>, PersistError> {
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        if session.as_ref().is_some_and(|conn| conn.is_closed()) {
            self.reopen(&mut session, "the lease session closed");
        }
        if session.is_none() {
            *session = Some(Conn::new(connect_session(&self.url)?));
        }
        let client = session.as_mut().expect("connected above");
        let scope = Scope::Tenant(id);
        let outcome = (|| {
            crate::set_tenant(client, scope)?;
            // Advisory locks stack within a session: a tenant this session already holds (opened
            // again after a failure, say) is not locked a second time, or one unlock would leave
            // it held.
            let held_here = self
                .held
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&id);
            if !held_here {
                let got: bool = client
                    .query_one(
                        "SELECT pg_try_advisory_lock($1, $2)",
                        &[&LEASE_NAMESPACE, &id],
                    )
                    .map_err(definite)?
                    .get(0);
                if !got {
                    return Ok(None);
                }
            }
            match bump_epoch(&mut **client, scope) {
                Ok(epoch) => Ok(Some(epoch)),
                Err(err) => {
                    // The lock was taken for a lease that was not made: give it back, or every
                    // other process would find the tenant busy with nobody holding it.
                    if !held_here {
                        let _ = client.execute(
                            "SELECT pg_advisory_unlock($1, $2)",
                            &[&LEASE_NAMESPACE, &id],
                        );
                    }
                    Err(err)
                }
            }
        })();
        match outcome {
            Ok(Some(epoch)) => {
                self.held
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id, Held { epoch, state });
                drop(session);
                self.ensure_thread();
                Ok(Some(epoch))
            }
            Ok(None) => Ok(None),
            Err(err) => {
                if client.is_closed() {
                    self.reopen(&mut session, &err.to_string());
                }
                Err(err)
            }
        }
    }

    fn release(&self, id: i32) {
        let removed = self
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if removed.is_none() {
            return;
        }
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(client) = session.as_mut() {
            if let Err(err) = client.execute(
                "SELECT pg_advisory_unlock($1, $2)",
                &[&LEASE_NAMESPACE, &id],
            ) {
                tracing::warn!(target: "refhir", tenant = id, "could not give up a writer lease: {err}");
            }
        }
    }

    fn ensure_thread(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        if let Err(err) = std::thread::Builder::new()
            .name("refhir-lease".into())
            .spawn(move || hub_keepalive(weak))
        {
            self.running.store(false, Ordering::SeqCst);
            tracing::error!(target: "refhir", "lease thread: {err}");
        }
    }

    /// The lease session failed (`reason`), and every lock it held went with it. Opens another
    /// and takes each held tenant's lease back, which is safe only where nobody took it in between:
    /// whoever takes a lease moves its epoch while holding the lock, so a lock that is free again
    /// and an epoch that is still this process's own mean the tenant was never anyone else's. A
    /// tenant that was is lost alone, as one whose epoch moved is. A process that cannot open a
    /// session at all, after [`REOPEN_ATTEMPTS`] tries, cannot tell which tenants are still its own,
    /// and exits.
    ///
    /// Called with the session's lock held, so no tenant is opened on a session being replaced.
    fn reopen(&self, session: &mut Option<Conn>, reason: &str) {
        // Dropping it closes it, and with it any lock it still had.
        *session = None;
        let held = self.held_epochs();
        if held.is_empty() {
            return;
        }
        tracing::warn!(
            target: "refhir",
            "the session that holds the tenants' leases failed ({reason}); taking them back on \
             another"
        );
        for attempt in 1..=REOPEN_ATTEMPTS {
            if attempt > 1 {
                std::thread::sleep(KEEPALIVE);
            }
            match self.take_back(&held) {
                Ok((client, lost)) => {
                    *session = Some(client);
                    for (id, why) in lost {
                        let state = self
                            .held
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&id)
                            .and_then(|held| held.state.upgrade());
                        if let Some(state) = state {
                            state.mark_lost(&format!("tenant {id}: {why}"));
                        }
                    }
                    tracing::info!(target: "refhir", attempt, "the tenants' leases are held on a new session");
                    return;
                }
                Err(err) => tracing::warn!(
                    target: "refhir",
                    attempt,
                    "could not take the tenants' leases back: {err}"
                ),
            }
        }
        self.session_failed(reason)
    }

    /// One try of [`Self::reopen`]: a new session holding the lease of each of `held` that is still
    /// this process's, and the tenants that are not, with why. Any failure drops the session, and
    /// with it the locks this try took, so the next try starts clean.
    fn take_back(&self, held: &[(i32, u64)]) -> Result<(Conn, Vec<(i32, String)>), PersistError> {
        let mut client = Conn::new(connect_session(&self.url)?);
        let key = PersistenceGlobalKey::WriterEpoch.as_str();
        let mut lost = Vec::new();
        for &(id, epoch) in held {
            let scope = Scope::Tenant(id);
            crate::set_tenant(&mut client, scope)?;
            let got: bool = client
                .query_one(
                    "SELECT pg_try_advisory_lock($1, $2)",
                    &[&LEASE_NAMESPACE, &id],
                )
                .map_err(definite)?
                .get(0);
            if !got {
                lost.push((id, "another process holds its lease now".to_string()));
                continue;
            }
            let current = client
                .query_opt(
                    &format!(
                        "SELECT json_value FROM persistence_globals WHERE {}key = $1",
                        scope.and()
                    ),
                    &[&key],
                )
                .map_err(definite)?
                .map(|row| row.get::<_, String>(0));
            let why = match current {
                Some(text) if text.trim().parse::<u64>().ok() == Some(epoch) => continue,
                Some(text) => format!("epoch is now {text}, this process held {epoch}"),
                None => "the writer epoch row is gone".to_string(),
            };
            client
                .execute(
                    "SELECT pg_advisory_unlock($1, $2)",
                    &[&LEASE_NAMESPACE, &id],
                )
                .map_err(definite)?;
            lost.push((id, why));
        }
        Ok((client, lost))
    }

    /// Every lease went with the session, and another process may hold them now.
    fn session_failed(&self, reason: &str) -> ! {
        lost(&format!(
            "the session that holds the tenants' leases failed: {reason}"
        ))
    }

    /// Every held tenant, with the epoch this process holds it at.
    pub(crate) fn held_epochs(&self) -> Vec<(i32, u64)> {
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, held)| (*id, held.epoch))
            .collect()
    }

    /// Checks every held tenant's epoch once, in one round trip.
    fn check(&self) {
        self.check_epochs(self.held_epochs());
    }

    /// [`Self::check`] of the leases in `held`, a copy that can be out of date by the time the
    /// session is free.
    pub(crate) fn check_epochs(&self, held: Vec<(i32, u64)>) {
        if held.is_empty() {
            return;
        }
        let key = PersistenceGlobalKey::WriterEpoch.as_str();
        let mut batch = String::new();
        for (id, _) in &held {
            batch.push_str(&format!(
                "SELECT set_config('refhir.tenant', '{id}', false);                  SELECT {id}, json_value FROM persistence_globals                  WHERE instance_id = {id} AND key = '{key}'; "
            ));
        }
        let rows = {
            let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
            let Some(client) = session.as_mut() else {
                self.reopen(&mut session, "the lease session is gone");
                return;
            };
            match client.simple_query(&batch) {
                Ok(rows) => rows,
                Err(err) if canceled_on_open_session(client, &err) => {
                    tracing::warn!(
                        target: "refhir",
                        "the writer lease check did not finish in time ({}); the session still \
                         holds the leases, checking again in {}s",
                        err.error_text(),
                        KEEPALIVE.as_secs()
                    );
                    return;
                }
                Err(err) => {
                    let reason = err.error_text();
                    self.reopen(&mut session, &reason);
                    return;
                }
            }
        };
        let mut seen: HashMap<i32, String> = HashMap::new();
        for message in rows {
            if let postgres::SimpleQueryMessage::Row(row) = message {
                if row.len() == 2 {
                    if let (Some(id), Some(value)) =
                        (row.get(0).and_then(|id| id.parse::<i32>().ok()), row.get(1))
                    {
                        seen.insert(id, value.to_string());
                    }
                }
            }
        }
        for (id, epoch) in held {
            let reason = match seen.get(&id) {
                Some(text) if text.trim().parse::<u64>().ok() == Some(epoch) => continue,
                Some(text) => format!("epoch is now {text}, this process held {epoch}"),
                None => "the writer epoch row is gone".to_string(),
            };
            let state = {
                // An open holds the session from before it moves the epoch until the new one is in
                // `held`, so with the session locked `held` has the last epoch this process took.
                let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
                let mut leases = self.held.lock().unwrap_or_else(|p| p.into_inner());
                // Closed since the copy was made, or closed and opened again: the lease that was
                // checked is over, and the one held now, if any, is for the next check.
                if leases.get(&id).map(|lease| lease.epoch) != Some(epoch) {
                    continue;
                }
                let state = leases.remove(&id).and_then(|lease| lease.state.upgrade());
                drop(leases);
                // Its writes are fenced by the epoch already; the lock goes too, so whoever moved
                // the epoch is not kept waiting for it.
                if let Some(client) = session.as_mut() {
                    let _ = client.execute(
                        "SELECT pg_advisory_unlock($1, $2)",
                        &[&LEASE_NAMESPACE, &id],
                    );
                }
                state
            };
            if let Some(state) = state {
                state.mark_lost(&format!("tenant {id}: {reason}"));
            }
        }
    }
}

fn hub_keepalive(hub: Weak<LeaseHub>) {
    loop {
        std::thread::sleep(KEEPALIVE);
        let Some(hub) = hub.upgrade() else {
            return;
        };
        hub.check();
    }
}

fn keepalive(mut client: Conn, scope: Scope, epoch: u64, release: Arc<AtomicBool>) {
    let key = PersistenceGlobalKey::WriterEpoch.as_str();
    let read_epoch = format!(
        "SELECT json_value FROM persistence_globals WHERE {}key = $1",
        scope.and()
    );
    loop {
        // Sleep in slices so a release request is honoured quickly.
        let mut slept = Duration::ZERO;
        while slept < KEEPALIVE {
            if release.load(Ordering::SeqCst) {
                drop(client);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
            slept += Duration::from_millis(100);
        }
        let current = client.query_opt(&read_epoch, &[&key]);
        match current {
            Ok(Some(row)) => {
                let text: String = row.get(0);
                if text.trim().parse::<u64>().ok() != Some(epoch) {
                    lost(&format!("epoch is now {text}, this process held {epoch}"));
                }
            }
            Ok(None) => lost("the writer epoch row is gone"),
            Err(err) if canceled_on_open_session(&client, &err) => tracing::warn!(
                target: "refhir",
                "the writer lease check did not finish in time ({}); the session still holds the \
                 lease, checking again in {}s",
                err.error_text(),
                KEEPALIVE.as_secs()
            ),
            Err(err) => lost(&format!("lease connection failed: {}", err.error_text())),
        }
    }
}

/// The lock may already belong to someone else, so this process must stop writing. Exiting is
/// the same answer `uncertain_persist` gives.
fn lost(reason: &str) -> ! {
    eprintln!("refhir: writer lease lost, exiting: {reason}");
    std::process::exit(70);
}

/// Test-only: switch the epoch check to `FOR UPDATE` to measure what the shared lock buys.
#[cfg(test)]
pub(crate) static EXCLUSIVE_EPOCH_CHECK: AtomicBool = AtomicBool::new(false);

fn epoch_lock_clause() -> &'static str {
    #[cfg(test)]
    if EXCLUSIVE_EPOCH_CHECK.load(Ordering::SeqCst) {
        return "FOR UPDATE";
    }
    "FOR SHARE"
}

/// Inside a write transaction: the epoch row must still be ours. `FOR SHARE` lets any number
/// of this process's concurrent persists read it together, while a successor's bump (an
/// update) waits for them and then makes every later check fail.
pub(crate) fn check_epoch(
    tx: &mut Transaction<'_>,
    scope: Scope,
    epoch: u64,
) -> Result<(), PersistError> {
    let key = PersistenceGlobalKey::WriterEpoch.as_str();
    let row = tx
        .query_opt(
            &format!(
                "SELECT json_value FROM persistence_globals WHERE {}key = $1 {}",
                scope.and(),
                epoch_lock_clause()
            ),
            &[&key],
        )
        .map_err(definite)?;
    held(row.map(|row| row.get::<_, String>(0)).as_deref(), epoch)
}

/// Begins a transaction and checks the epoch as `check_epoch` does, in one round trip. After an
/// error the caller rolls the transaction back.
pub(crate) fn begin_checked(
    client: &mut Client,
    scope: Scope,
    epoch: Option<u64>,
) -> Result<(), PersistError> {
    let Some(epoch) = epoch else {
        return client.batch_execute("BEGIN").map_err(definite);
    };
    // The key is a constant and the tenant an `i32`, so the literals are safe.
    let messages = client
        .simple_query(&format!(
            "BEGIN; SELECT json_value FROM persistence_globals WHERE {}key = '{}' {}",
            scope.and(),
            PersistenceGlobalKey::WriterEpoch.as_str(),
            epoch_lock_clause()
        ))
        .map_err(definite)?;
    let text = messages.iter().find_map(|message| match message {
        postgres::SimpleQueryMessage::Row(row) => Some(row.get(0)),
        _ => None,
    });
    held(text.flatten(), epoch)
}

/// Whether the epoch row's `text` is still `epoch`.
fn held(text: Option<&str>, epoch: u64) -> Result<(), PersistError> {
    let current = text.and_then(|text| text.trim().parse::<u64>().ok());
    match current {
        Some(current) if current == epoch => Ok(()),
        Some(current) => Err(PersistError::Fenced(format!(
            "writer epoch is {current}, this process held {epoch}"
        ))),
        None => Err(PersistError::Fenced(format!(
            "writer epoch row is gone, this process held {epoch}"
        ))),
    }
}

/// Whether some process holds tenant `id`'s writer lease. It reads the lock table and takes
/// nothing, so asking cannot make a primary that is starting at that moment find the lease busy
/// (a `try_lock` and release would, for the instant it held it).
pub(crate) fn is_held(client: &mut impl GenericClient, id: i32) -> Result<bool, PersistError> {
    // A two-part advisory lock shows as `classid`, `objid` and `objsubid = 2`.
    let held: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objsubid = 2 AND classid = $1::int4::oid AND objid = $2::int4::oid \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
            &[&LEASE_NAMESPACE, &id],
        )
        .map_err(definite)?
        .get(0);
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ends of a lease session probe an idle link, so a dead one ends the session (and frees
    /// the lock) in about a minute.
    #[test]
    fn a_lease_session_keeps_its_link_alive_on_both_ends() {
        let Some(url) = crate::tests::test_url("lease keepalives") else {
            return;
        };
        let mut client = connect_session(&url).expect("connect");
        let show = |client: &mut Client, name: &str| -> String {
            client
                .query_one(&format!("SHOW {name}"), &[])
                .unwrap()
                .get(0)
        };
        assert_eq!(show(&mut client, "statement_timeout"), "5s");
        // A Unix socket has no TCP settings: the server reports 0 for each.
        let tcp = show(&mut client, "tcp_keepalives_idle") != "0";
        if tcp {
            assert_eq!(show(&mut client, "tcp_keepalives_idle"), "30");
            assert_eq!(show(&mut client, "tcp_keepalives_interval"), "10");
            assert_eq!(show(&mut client, "tcp_keepalives_count"), "3");
            assert_eq!(show(&mut client, "tcp_user_timeout"), "30000");
        }
    }
}
