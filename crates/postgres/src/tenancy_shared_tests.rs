//! Many tenants served through one process's [`SharedConnections`], against a real Postgres
//! (`REFHIR_TEST_POSTGRES_URL`): the shared pool, the shared lease session, the shared listener,
//! the registry the admin API changes, and upgrading a database that holds tenants.

use std::sync::Arc;
use std::time::Duration;

use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, Lease, Persistence, PersistenceReader,
};
use refhir_types::{DocumentId, TabletId, Timestamp};
use serde_json::json;

use crate::tenancy_tests::{
    app_url, check_twins, client, digests, operator_url, poison, shared, suite,
};
use crate::tests::{fresh_database, test_url};
use crate::{Created, PostgresPersistence, SharedConnections, SharedOptions};

fn connections(url: &str, pool_size: usize) -> Arc<SharedConnections> {
    SharedConnections::connect(
        url,
        &SharedOptions {
            pool_size,
            create_schema: true,
        },
    )
    .expect("shared connections")
}

fn doc(id: &str, ts: u64, text: &str) -> DocumentLogEntry {
    DocumentLogEntry {
        ts: Timestamp::from_u64(ts).unwrap(),
        id: DocumentId::new(TabletId::new("Patient"), id),
        value: Some(text.to_string()),
        prev_ts: None,
    }
}

fn read_all(p: &PostgresPersistence) -> Vec<String> {
    p.load_documents(
        refhir_persistence::TimestampRange {
            start_inclusive: Timestamp::ZERO,
            end_exclusive: Timestamp::from_u64(1 << 40).unwrap(),
        },
        refhir_types::Order::Asc,
    )
    .unwrap()
    .into_iter()
    .filter_map(|row| row.value)
    .collect()
}

/// One connection serves two tenants in turn, so every checkout switches the tenant it serves.
/// Under row-level security (the application's role), a switch that did not happen would show
/// the other tenant nothing, or refuse its write; with the superuser, the statements' own tenant
/// would have to be right. The store suite runs beside a tenant that twins every row, and the
/// twins come out untouched.
#[test]
fn one_pool_serves_tenants_in_turn_and_each_keeps_to_its_own_rows() {
    let Some(admin) = test_url("tenancy: shared pool") else {
        return;
    };
    let url = shared(&admin, "tshpool", &["a", "b", "c", "poison"]);
    poison(&url, "poison");
    let shared = connections(&app_url(&url), 1);
    let a = PostgresPersistence::open_tenant(&shared, "a", 1).unwrap();
    let b = PostgresPersistence::open_tenant(&shared, "b", 1).unwrap();
    // The store suite wants a tenant that holds nothing yet.
    let c = PostgresPersistence::open_tenant(&shared, "c", 1).unwrap();
    assert!(a.row_security_applies());

    for round in 0..3u64 {
        a.write(&[doc("p1", 10 + round, "a")], &[], ConflictStrategy::Error)
            .unwrap();
        b.write(&[doc("p1", 10 + round, "b")], &[], ConflictStrategy::Error)
            .unwrap();
    }
    assert_eq!(read_all(&a), ["a", "a", "a"]);
    assert_eq!(read_all(&b), ["b", "b", "b"]);
    let (before_a, before_b) = (digests(&url, "a"), digests(&url, "b"));
    suite(&c);
    assert_eq!(digests(&url, "a"), before_a, "the suite on c changed a");
    assert_eq!(digests(&url, "b"), before_b, "the suite on c changed b");
    assert_eq!(read_all(&a), ["a", "a", "a"]);
    assert!(
        check_twins(&url, "poison") > 0,
        "the poison tenant made no twins"
    );
    // The pool never opened a second connection to do it.
    assert_eq!(shared.stats().open, 1);
}

/// A tenant may hold its share of the pool and no more, so one busy tenant cannot keep the others
/// waiting for every connection.
#[test]
fn a_tenant_holds_no_more_than_its_share_of_the_pool() {
    let Some(admin) = test_url("tenancy: pool share") else {
        return;
    };
    let url = shared(&admin, "tshshare", &["busy", "other"]);
    let shared = connections(&operator_url(&url), 3);
    let busy = PostgresPersistence::open_tenant(&shared, "busy", 1).unwrap();
    let other = PostgresPersistence::open_tenant(&shared, "other", 2).unwrap();
    // `busy` holds its one connection until told to let go, from another thread.
    let (holding, held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = {
        let busy = busy.clone();
        std::thread::spawn(move || {
            let guard = busy.inner.lock().unwrap();
            holding.send(()).unwrap();
            released.recv().unwrap();
            drop(guard);
        })
    };
    held.recv().unwrap();
    // `other` is served while `busy` holds its share: from the connections `busy` may not take.
    other
        .write(&[doc("quick", 5, "y")], &[], ConflictStrategy::Error)
        .unwrap();
    // A second request of `busy` waits for its own first one, though the pool has room.
    let (done, finished) = std::sync::mpsc::channel();
    let waiter = {
        let busy = busy.clone();
        std::thread::spawn(move || {
            busy.write(&[doc("later", 6, "z")], &[], ConflictStrategy::Error)
                .unwrap();
            done.send(()).unwrap();
        })
    };
    assert!(
        finished.recv_timeout(Duration::from_millis(500)).is_err(),
        "busy took more than its share of the pool"
    );
    release.send(()).unwrap();
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("busy never got its connection back");
    waiter.join().unwrap();
    holder.join().unwrap();
    let stats = busy.pool_stats().unwrap();
    assert_eq!((stats.max, stats.peak_in_use), (1, 1));
    assert!(stats.waits >= 1);
}

/// A role that may not delete audit rows removes a tenant and leaves its audit rows, and one that
/// may not delete from another table removes nothing.
#[test]
fn a_purge_checks_what_the_role_may_delete_before_it_removes_anything() {
    let Some(admin) = test_url("tenancy: purge privileges") else {
        return;
    };
    use refhir_persistence::{AuditRow, GovernanceStore as _};
    let url = shared(&admin, "tshpurgepriv", &["acme"]);
    let app = app_url(&url);
    let acme = PostgresPersistence::open_tenant(&connections(&app, 2), "acme", 1).unwrap();
    acme.write(&[doc("p1", 5, "x")], &[], ConflictStrategy::Error)
        .unwrap();
    let row = AuditRow {
        ts_ms: 1,
        request_id: "r1".into(),
        source: "http".into(),
        action: "R".into(),
        subtype: "read".into(),
        ..AuditRow::default()
    };
    acme.audit_append(&[row], None).unwrap();
    drop(acme);
    let rows = |table: &str| crate::tenancy_tests::rows_of(&url, "acme", table);
    let (documents, audit) = (rows("documents"), rows("audit_log"));
    assert!(documents > 0 && audit == 1);
    let id = crate::tenancy_tests::tenant_id(&url, "acme");
    let role = crate::tenancy_tests::APP_ROLE;
    let mut admin_client = client(&url);
    let shared = connections(&app, 2);
    shared
        .delete_tenant("acme", crate::Keep::Seconds(0))
        .unwrap();

    admin_client
        .batch_execute(&format!("REVOKE DELETE ON indexes FROM {role}"))
        .unwrap();
    let refused = shared
        .purge_tenant("acme", &|_, _| Ok(()))
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("indexes") && refused.contains("Nothing was removed"),
        "{refused}"
    );
    assert_eq!((rows("documents"), rows("audit_log")), (documents, audit));
    admin_client
        .batch_execute(&format!(
            "GRANT DELETE ON indexes TO {role}; REVOKE DELETE ON audit_log FROM {role}"
        ))
        .unwrap();

    shared.purge_tenant("acme", &|_, _| Ok(())).unwrap();
    assert!(shared.get_tenant("acme").unwrap().is_none());
    let mut id_rows = |table: &str| -> i64 {
        admin_client
            .query_one(
                &format!("SELECT count(*) FROM {table} WHERE instance_id = {id}"),
                &[],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(id_rows("documents"), 0);
    assert_eq!(id_rows("audit_log"), 1, "the audit rows stay");
}

/// A tenant's share can be changed while it is open: a higher one lets go on whoever waits, and a
/// lower one takes nothing away and holds once what is in use comes back.
#[test]
fn a_tenants_share_of_the_pool_changes_while_it_is_open() {
    let Some(admin) = test_url("tenancy: pool share changed") else {
        return;
    };
    let url = shared(&admin, "tshreshare", &["busy"]);
    // One more than the share: the pool keeps one connection for commits.
    let shared = connections(&operator_url(&url), 4);
    let busy = PostgresPersistence::open_tenant(&shared, "busy", 1).unwrap();
    // Each holder says when it has a connection, and keeps it until told to let go.
    let hold = || {
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let busy = busy.clone();
        let thread = std::thread::spawn(move || {
            let guard = busy.inner.lock().unwrap();
            holding.send(()).unwrap();
            released.recv().unwrap();
            drop(guard);
        });
        (held, release, thread)
    };
    let (soon, never) = (Duration::from_secs(30), Duration::from_millis(500));
    let first = hold();
    first.0.recv_timeout(soon).unwrap();
    let (second, third) = (hold(), hold());
    assert!(second.0.recv_timeout(never).is_err() && third.0.try_recv().is_err());
    // Both that waited go on, without the first giving its connection back.
    busy.set_connection_share(3);
    second.0.recv_timeout(soon).expect("the second still waits");
    third.0.recv_timeout(soon).expect("the third still waits");
    assert_eq!(busy.pool_stats().unwrap().in_use, 3);

    busy.set_connection_share(1);
    let stats = busy.pool_stats().unwrap();
    assert_eq!((stats.max, stats.in_use), (1, 3), "nothing is taken away");
    let fourth = hold();
    for (_, release, thread) in [first, second] {
        release.send(()).unwrap();
        thread.join().unwrap();
    }
    assert!(
        fourth.0.recv_timeout(never).is_err(),
        "one is in use, which is the whole share"
    );
    third.1.send(()).unwrap();
    third.2.join().unwrap();
    fourth.0.recv_timeout(soon).expect("the share is free");
    fourth.1.send(()).unwrap();
    fourth.2.join().unwrap();
}

/// Every tenant's lease is held on one session. Another process (another `SharedConnections`)
/// finds each busy, takes one once it is given up, and a tenant served by a process of its own
/// is never confused with them.
#[test]
fn one_session_holds_every_tenants_lease() {
    let Some(admin) = test_url("tenancy: lease session") else {
        return;
    };
    let url = shared(&admin, "tshlease", &["a", "b"]);
    let first = connections(&operator_url(&url), 2);
    let second = connections(&operator_url(&url), 2);
    let a1 = PostgresPersistence::open_tenant(&first, "a", 1).unwrap();
    let b1 = PostgresPersistence::open_tenant(&first, "b", 1).unwrap();
    assert!(matches!(
        a1.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    assert!(matches!(
        b1.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    assert_eq!(first.lease.held().len(), 2);

    let a2 = PostgresPersistence::open_tenant(&second, "a", 1).unwrap();
    let b2 = PostgresPersistence::open_tenant(&second, "b", 1).unwrap();
    assert!(matches!(
        a2.try_acquire_writer_lease().unwrap(),
        Lease::Busy
    ));
    assert!(matches!(
        b2.try_acquire_writer_lease().unwrap(),
        Lease::Busy
    ));
    // A process started for one tenant alone sees the lease taken too.
    let alone = crate::tenancy_tests::open(&url, "a");
    assert!(matches!(
        alone.try_acquire_writer_lease().unwrap(),
        Lease::Busy
    ));
    let listed = crate::list_tenants(&operator_url(&url)).unwrap();
    assert!(listed.iter().all(|tenant| tenant.primary_running));

    // Giving up `a` leaves `b` held, and lets the other process take `a`.
    a1.release_writer_lease();
    assert_eq!(first.lease.held().len(), 1);
    assert!(matches!(
        a2.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    assert!(matches!(
        b2.try_acquire_writer_lease().unwrap(),
        Lease::Busy
    ));
    // The writes of the process that gave `a` up are fenced.
    let fenced = a1.write(&[doc("late", 99, "x")], &[], ConflictStrategy::Error);
    assert!(
        matches!(fenced, Err(refhir_persistence::PersistError::Fenced(_))),
        "{fenced:?}"
    );
    b1.write(&[doc("still", 99, "x")], &[], ConflictStrategy::Error)
        .unwrap();
}

/// A tenant whose epoch another process moved (it took the tenant over) is lost alone: the
/// process is told, and goes on serving its other tenants.
#[test]
fn losing_one_tenants_lease_leaves_the_others() {
    let Some(admin) = test_url("tenancy: lease lost") else {
        return;
    };
    let url = shared(&admin, "tshlost", &["a", "b"]);
    let first = connections(&operator_url(&url), 2);
    let a = PostgresPersistence::open_tenant(&first, "a", 1).unwrap();
    let b = PostgresPersistence::open_tenant(&first, "b", 1).unwrap();
    let (told, heard) = std::sync::mpsc::channel();
    a.on_writer_lease_lost(move |reason| {
        let _ = told.send(reason.to_string());
    });
    assert!(matches!(
        a.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    assert!(matches!(
        b.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    let id = crate::tenancy_tests::tenant_id(&url, "a");
    client(&url)
        .execute(
            "UPDATE persistence_globals SET json_value = '999' \
             WHERE instance_id = $1 AND key = 'writer_epoch'",
            &[&id],
        )
        .unwrap();
    let reason = heard.recv_timeout(Duration::from_secs(10)).expect("told");
    assert!(reason.contains("999"), "{reason}");
    assert!(a.writer_lease_lost() && !b.writer_lease_lost());
    b.write(&[doc("on", 5, "x")], &[], ConflictStrategy::Error)
        .unwrap();
    assert_eq!(first.lease.held().len(), 1);
    // The lock went with it: another process takes the tenant.
    let second = connections(&operator_url(&url), 1);
    let taken = PostgresPersistence::open_tenant(&second, "a", 1).unwrap();
    assert!(matches!(
        taken.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
}

/// A lease check copies the epochs it goes by, and then waits for the lease session. A tenant closed
/// and opened again in between has a newer epoch, and it is this process's own: the tenant stays
/// held. It used to be taken for one that another process took over, and stopped.
#[test]
fn a_tenant_opened_again_during_a_lease_check_stays_held() {
    let Some(admin) = test_url("tenancy: opened again during a lease check") else {
        return;
    };
    let url = shared(&admin, "tshagain", &["a"]);
    let first = connections(&operator_url(&url), 2);
    let open = |process: &Arc<SharedConnections>| {
        let tenant = PostgresPersistence::open_tenant(process, "a", 1).unwrap();
        let lease = tenant.try_acquire_writer_lease().unwrap();
        (tenant, lease)
    };
    let (before, lease) = open(&first);
    assert!(matches!(lease, Lease::Held { .. }), "{lease:?}");

    let copied = first.lease.held_epochs();
    before.release_writer_lease();
    let (again, lease) = open(&first);
    assert!(matches!(lease, Lease::Held { .. }), "{lease:?}");
    first.lease.check_epochs(copied);

    assert!(!again.writer_lease_lost());
    assert_eq!(first.lease.held().len(), 1);
    // The lock is held too: another process finds the tenant busy.
    let second = connections(&operator_url(&url), 1);
    assert!(matches!(open(&second).1, Lease::Busy));
}

/// A lease check that Postgres cancels (it waited past the session's `statement_timeout`, here on a
/// lock someone holds on `persistence_globals`, on a busy machine on a slow disk) leaves the
/// session and its locks in place. The process keeps every tenant and checks again; it used to
/// exit, which ends this test binary.
#[test]
fn a_lease_check_that_runs_out_of_time_keeps_the_leases() {
    let Some(admin) = test_url("tenancy: slow lease check") else {
        return;
    };
    let url = shared(&admin, "tshslow", &["a", "b"]);
    let first = connections(&operator_url(&url), 2);
    let a = PostgresPersistence::open_tenant(&first, "a", 1).unwrap();
    let b = PostgresPersistence::open_tenant(&first, "b", 1).unwrap();
    for tenant in [&a, &b] {
        assert!(matches!(
            tenant.try_acquire_writer_lease().unwrap(),
            Lease::Held { .. }
        ));
    }
    // Longer than the check's 5 s timeout, so at least one check (every 2 s) is canceled.
    let mut blocker = client(&url);
    let mut tx = blocker.transaction().unwrap();
    tx.batch_execute("LOCK TABLE persistence_globals IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    std::thread::sleep(Duration::from_secs(8));
    tx.commit().unwrap();
    std::thread::sleep(Duration::from_secs(3));

    assert_eq!(first.lease.held().len(), 2);
    assert!(!a.writer_lease_lost() && !b.writer_lease_lost());
    a.write(&[doc("after", 5, "x")], &[], ConflictStrategy::Error)
        .unwrap();
    // Still the lock holder: another process finds the tenant busy.
    let second = connections(&operator_url(&url), 1);
    let again = PostgresPersistence::open_tenant(&second, "a", 1).unwrap();
    assert!(matches!(
        again.try_acquire_writer_lease().unwrap(),
        Lease::Busy
    ));
}

/// A lease session that dies (the server ended it, the network dropped it) takes its locks with
/// it. Nobody took the tenants in between, so their epochs are still this process's: it takes the
/// leases back on a new session and goes on, rather than exiting.
#[test]
fn a_lease_session_that_dies_is_reopened_and_its_leases_taken_back() {
    let Some(admin) = test_url("tenancy: lease session reopened") else {
        return;
    };
    let url = shared(&admin, "tshreopen", &["a", "b"]);
    let first = connections(&operator_url(&url), 2);
    let a = PostgresPersistence::open_tenant(&first, "a", 1).unwrap();
    let b = PostgresPersistence::open_tenant(&first, "b", 1).unwrap();
    for tenant in [&a, &b] {
        assert!(matches!(
            tenant.try_acquire_writer_lease().unwrap(),
            Lease::Held { .. }
        ));
    }
    let lease_session = |url: &str| -> Option<i32> {
        client(url)
            .query_opt(
                "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
                 AND objsubid = 2 AND classid = $1::int4::oid \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 LIMIT 1",
                &[&crate::lease::LEASE_NAMESPACE],
            )
            .unwrap()
            .map(|row| row.get(0))
    };
    let old = lease_session(&url).expect("a lease session");
    client(&url)
        .execute("SELECT pg_terminate_backend($1)", &[&old])
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let new = loop {
        match lease_session(&url) {
            Some(pid) if pid != old => break pid,
            _ if std::time::Instant::now() > deadline => panic!("the leases were not taken back"),
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    assert_ne!(new, old);
    assert_eq!(first.lease.held().len(), 2);
    assert!(!a.writer_lease_lost() && !b.writer_lease_lost());
    b.write(&[doc("back", 5, "x")], &[], ConflictStrategy::Error)
        .unwrap();
}

/// While the lease session is down its locks are free, and a tenant another process took in that
/// time has a new epoch. That tenant is lost alone when the session is reopened; the others are
/// taken back.
#[test]
fn a_tenant_taken_while_the_lease_session_was_down_is_lost_alone() {
    let Some(admin) = test_url("tenancy: lease taken while down") else {
        return;
    };
    let url = shared(&admin, "tshtaken", &["a", "b"]);
    let first = connections(&operator_url(&url), 2);
    let a = PostgresPersistence::open_tenant(&first, "a", 1).unwrap();
    let b = PostgresPersistence::open_tenant(&first, "b", 1).unwrap();
    let (told, heard) = std::sync::mpsc::channel();
    a.on_writer_lease_lost(move |reason| {
        let _ = told.send(reason.to_string());
    });
    for tenant in [&a, &b] {
        assert!(matches!(
            tenant.try_acquire_writer_lease().unwrap(),
            Lease::Held { .. }
        ));
    }
    let id = crate::tenancy_tests::tenant_id(&url, "a");
    let admin_client = || client(&url);
    let old: i32 = admin_client()
        .query_one(
            "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objsubid = 2 AND classid = $1::int4::oid AND objid = $2::int4::oid \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[&crate::lease::LEASE_NAMESPACE, &id],
        )
        .unwrap()
        .get(0);
    // In one go, so the hub's next check (every 2 s) finds both: the session ends and another
    // process takes `a` (its epoch moves) before this one can look.
    admin_client()
        .batch_execute(&format!(
            "SELECT pg_terminate_backend({old}); \
             UPDATE persistence_globals SET json_value = '999' \
             WHERE instance_id = {id} AND key = 'writer_epoch'"
        ))
        .unwrap();
    let reason = heard.recv_timeout(Duration::from_secs(20)).expect("told");
    assert!(reason.contains("999"), "{reason}");
    assert!(a.writer_lease_lost() && !b.writer_lease_lost());
    assert_eq!(first.lease.held().len(), 1);
    b.write(&[doc("kept", 5, "x")], &[], ConflictStrategy::Error)
        .unwrap();
}

/// A replica of each tenant listens on the one connection the process shares, and hears only
/// its own tenant's publishes.
#[test]
fn one_listener_wakes_only_the_tenant_that_published() {
    let Some(admin) = test_url("tenancy: shared listener") else {
        return;
    };
    let url = shared(&admin, "tshlisten", &["a", "b"]);
    let writers = connections(&operator_url(&url), 2);
    let readers = connections(&operator_url(&url), 2);
    let a = PostgresPersistence::open_tenant(&writers, "a", 1).unwrap();
    let a_reader = PostgresPersistence::open_tenant(&readers, "a", 1).unwrap();
    let b_reader = PostgresPersistence::open_tenant(&readers, "b", 1).unwrap();
    // Settle: the hub listens, and wakes each subscriber once when it starts listening.
    a_reader.wait_for_publish(Duration::from_secs(2));
    b_reader.wait_for_publish(Duration::from_secs(2));
    while a_reader.wait_for_publish(Duration::from_millis(300)) {}
    while b_reader.wait_for_publish(Duration::from_millis(300)) {}

    assert!(matches!(
        a.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    a.advance_published_ts(Timestamp::from_u64(7).unwrap())
        .unwrap();
    assert!(
        a_reader.wait_for_publish(Duration::from_secs(5)),
        "a's reader heard nothing"
    );
    assert!(
        !b_reader.wait_for_publish(Duration::from_millis(500)),
        "b's reader heard a"
    );
}

/// The registry the admin API changes: creating is idempotent, a deleted tenant is not served and
/// can be restored until its grace period is over, and then its rows are removed, but never
/// while a process holds its lease.
#[test]
fn the_registry_creates_deletes_restores_and_purges() {
    let Some(admin) = test_url("tenancy: registry") else {
        return;
    };
    let url = shared(&admin, "tshreg", &[]);
    let operator = operator_url(&url);
    let shared = connections(&operator, 2);
    let watch = shared.watch_registry();
    let settings = json!({"smart": false, "packages": ["x@1"]});
    let created = shared.create_tenant("acme", &settings).unwrap();
    let Created::New(tenant) = created else {
        panic!("not new: {created:?}")
    };
    assert_eq!(tenant.settings, settings);
    assert!(
        watch.wait(Duration::from_secs(5)),
        "the create was not announced"
    );
    let signature = shared.registry_signature().unwrap();
    // Asking again finds it, with what it was created with.
    match shared.create_tenant("acme", &json!({"other": 1})).unwrap() {
        Created::Existing(found) => assert_eq!(found.settings, settings),
        other => panic!("{other:?}"),
    }
    assert_eq!(shared.registry_signature().unwrap(), signature);

    let acme = PostgresPersistence::open_tenant(&shared, "acme", 1).unwrap();
    assert!(matches!(
        acme.try_acquire_writer_lease().unwrap(),
        Lease::Held { .. }
    ));
    acme.write(&[doc("p", 3, "x")], &[], ConflictStrategy::Error)
        .unwrap();

    // Deleted: not opened again, and announced.
    let deleted = shared
        .delete_tenant("acme", crate::Keep::Seconds(3600))
        .unwrap()
        .unwrap();
    assert!(deleted.is_deleted() && deleted.purge_after.is_some());
    assert!(watch.wait(Duration::from_secs(5)));
    assert_ne!(shared.registry_signature().unwrap(), signature);
    let refused = PostgresPersistence::open_tenant(&shared, "acme", 1);
    assert!(refused.is_err());
    // Deleting again keeps the time it was given.
    let again = shared
        .delete_tenant("acme", crate::Keep::Seconds(1))
        .unwrap()
        .unwrap();
    assert_eq!(again.purge_after, deleted.purge_after);
    assert!(shared.tenants_due_for_purge().unwrap().is_empty());
    assert!(
        shared
            .purge_tenant("acme", &|_, _| panic!("not due"))
            .is_err(),
        "purged inside its grace period"
    );

    // Restored, it is served again with what it held.
    let restored = shared.restore_tenant("acme").unwrap().unwrap();
    assert!(!restored.is_deleted());
    assert!(PostgresPersistence::open_tenant(&shared, "acme", 1).is_ok());

    // Past its grace period it is removed, but not while its lease is held.
    shared
        .delete_tenant("acme", crate::Keep::Seconds(0))
        .unwrap();
    assert_eq!(shared.tenants_due_for_purge().unwrap(), ["acme"]);
    let held = shared.purge_tenant("acme", &|_, _| panic!("held"));
    let held = held.unwrap_err().to_string();
    assert!(held.contains("primary running"), "{held}");
    acme.write_binary_objects(&[("a".repeat(64), 7), ("b".repeat(64), 8)], &[])
        .unwrap();
    acme.release_writer_lease();
    // Its files go first. If that fails, every row stays, and it can be brought back or removed.
    let rows = || crate::tenancy_tests::rows_of(&url, "acme", "documents");
    let before = rows();
    let down = |_: &str, _: u64| {
        Err(refhir_persistence::PersistError::Definite(
            "the store is down".into(),
        ))
    };
    let failed = shared.purge_tenant("acme", &down).unwrap_err().to_string();
    assert!(failed.contains("the store is down"), "{failed}");
    assert_eq!(rows(), before);
    assert_eq!(shared.tenants_due_for_purge().unwrap(), ["acme"]);
    assert!(!shared.restore_tenant("acme").unwrap().unwrap().is_deleted());
    shared
        .delete_tenant("acme", crate::Keep::Seconds(0))
        .unwrap();
    // From the moment its files go, it is not brought back.
    let files = |name: &str, recorded: u64| {
        assert_eq!((name, recorded), ("acme", 2));
        let refused = shared.restore_tenant(name).unwrap_err().to_string();
        assert!(refused.contains("being removed"), "{refused}");
        assert_eq!(rows(), before);
        Ok(())
    };
    let removed = shared.purge_tenant("acme", &files).unwrap();
    assert!(removed > 0);
    assert!(shared.get_tenant("acme").unwrap().is_none());
    assert_eq!(crate::tenancy_tests::rows_of(&url, "acme", "documents"), 0);
    // The name is free again.
    assert!(matches!(
        shared.create_tenant("acme", &json!({})).unwrap(),
        Created::New(_)
    ));
}

/// A closed tenant can be kept with no end, and its day changed: nothing takes it until someone
/// says so, and then it goes at once. One that is being removed or read is not changed.
#[test]
fn a_closed_tenant_is_kept_until_told_otherwise() {
    use crate::{Keep, Phase};
    let Some(admin) = test_url("tenancy: closed with no end") else {
        return;
    };
    let url = shared(&admin, "tshkeep", &["acme", "other"]);
    let shared = connections(&operator_url(&url), 2);
    let held = shared
        .delete_tenant("acme", Keep::UntilTold)
        .unwrap()
        .unwrap();
    assert!(held.is_deleted() && held.purge_after.is_none());
    assert!(shared.tenants_due_for_purge().unwrap().is_empty());
    let refused = shared.purge_tenant("acme", &|_, _| panic!("not due"));
    assert!(refused.is_err());
    // It can be brought back, as any closed tenant can.
    assert!(!shared.restore_tenant("acme").unwrap().unwrap().is_deleted());
    let open = shared
        .keep_deleted_tenant("acme", Keep::UntilTold)
        .unwrap_err();
    assert!(crate::is_busy(&open), "{open}");
    assert!(shared
        .keep_deleted_tenant("ghost", Keep::UntilTold)
        .unwrap()
        .is_none());

    // Given a day, and then none again.
    shared.delete_tenant("acme", Keep::UntilTold).unwrap();
    let day = shared
        .keep_deleted_tenant("acme", Keep::Seconds(3600))
        .unwrap()
        .unwrap();
    assert!(day.purge_after.is_some());
    let none = shared
        .keep_deleted_tenant("acme", Keep::UntilTold)
        .unwrap()
        .unwrap();
    assert!(none.purge_after.is_none());

    // An archive being read holds the tenant: it is not removed, and its day stays as it was.
    let id = crate::tenancy_tests::tenant_id(&url, "acme");
    let mut reader = client(&url);
    reader
        .execute(
            "SELECT pg_advisory_lock_shared($1, $2)",
            &[&crate::tenant::ARCHIVE_NAMESPACE, &id],
        )
        .unwrap();
    let busy = shared
        .remove_deleted_tenant("acme", &|_, _| panic!("read"))
        .unwrap_err();
    assert!(crate::is_busy(&busy), "{busy}");
    let after = shared.get_tenant("acme").unwrap().unwrap();
    assert!(after.purge_after.is_none() && after.phase.is_none());
    drop(reader);

    // A file store that fails leaves the tenant as it was, with its day.
    let down = |_: &str, _: u64| Err(refhir_persistence::PersistError::Definite("down".into()));
    let removed = || (0..100).find_map(|_| shared.remove_deleted_tenant("acme", &down).err());
    let failed = removed().unwrap().to_string();
    assert!(
        failed.contains("down") || failed.contains("archived"),
        "{failed}"
    );
    let after = shared.get_tenant("acme").unwrap().unwrap();
    assert!(after.purge_after.is_none() && after.phase.is_none());

    // While it is being removed it says so, and is neither brought back nor given another day.
    let files = |name: &str, _: u64| {
        let now = shared.get_tenant(name).unwrap().unwrap();
        assert_eq!(now.phase, Some(Phase::Removing));
        assert_eq!(now.status(), "removing");
        assert!(crate::is_busy(&shared.restore_tenant(name).unwrap_err()));
        let kept = shared.keep_deleted_tenant(name, Keep::UntilTold);
        assert!(crate::is_busy(&kept.unwrap_err()));
        Ok(())
    };
    shared.remove_deleted_tenant("acme", &files).unwrap();
    assert!(shared.get_tenant("acme").unwrap().is_none());

    // One whose removal stopped half way is not brought back, and the next look finishes it.
    shared.delete_tenant("other", Keep::UntilTold).unwrap();
    client(&url)
        .batch_execute(
            "UPDATE refhir_tenants SET phase = 'removing', purge_after = now() \
             WHERE name = 'other'",
        )
        .unwrap();
    assert!(crate::is_busy(&shared.restore_tenant("other").unwrap_err()));
    assert_eq!(shared.tenants_due_for_purge().unwrap(), ["other"]);
    shared.purge_tenant("other", &|_, _| Ok(())).unwrap();
    assert!(shared.get_tenant("other").unwrap().is_none());
}

/// A loaded tenant says that it is loading until a process has opened it: until then it can be
/// opened, and is not removed, read or brought back.
#[test]
fn a_loaded_tenant_is_loading_until_it_is_open() {
    use crate::Keep;
    let Some(admin) = test_url("tenancy: loaded and not open") else {
        return;
    };
    let url = shared(&admin, "tshloaded", &["other"]);
    let shared = connections(&operator_url(&url), 2);
    let load = |name: &str| {
        let begun = shared.begin_load(name, &json!({}), &|_, _| Ok(()));
        let begun = begun.unwrap().unwrap();
        assert!(begun.is_deleted());
        // Not before it is whole.
        shared.load_opened(&begun).unwrap();
        let begun = shared.get_tenant(name).unwrap().unwrap();
        assert_eq!(begun.status(), "loading");
        shared.finish_load(&begun, &json!({})).unwrap()
    };
    let loaded = load("acme");
    assert!(!loaded.is_deleted());
    assert_eq!(loaded.status(), "loading");
    assert!(shared.tenants_due_for_purge().unwrap().is_empty());
    assert!(crate::is_busy(&shared.restore_tenant("acme").unwrap_err()));
    assert!(crate::is_busy(
        &shared.tenant_snapshot("acme").err().unwrap()
    ));
    shared.load_opened(&loaded).unwrap();
    let open = shared.get_tenant("acme").unwrap().unwrap();
    assert_eq!(open.status(), "active");
    assert_eq!(open.updated_at, loaded.updated_at, "nothing to act on");
    assert_eq!(
        shared.restore_tenant("acme").unwrap().unwrap().status(),
        "active"
    );

    // One that no process opened can be closed and brought back like any other.
    load("never");
    let closed = shared.delete_tenant("never", Keep::UntilTold).unwrap();
    assert_eq!(closed.unwrap().status(), "deleted");
    assert_eq!(
        shared.restore_tenant("never").unwrap().unwrap().status(),
        "active"
    );
}

/// The tenant a process makes at its start to get ready (see [`crate::WARM_TENANT`]) is opened as
/// any tenant is, and is nobody's to name, list, change or delete.
#[test]
fn the_warm_up_tenant_is_a_tenant_nobody_sees() {
    let Some(admin) = test_url("tenancy: warm-up tenant") else {
        return;
    };
    let url = shared(&admin, "tshwarm", &["acme"]);
    let shared = connections(&operator_url(&url), 2);
    let signature = shared.registry_signature().unwrap();
    shared.make_warm_tenant().unwrap();
    // It is a registry row that the registry's readers do not show, and its signature does not move.
    assert_eq!(shared.registry_signature().unwrap(), signature);
    let names = |tenants: Vec<crate::Tenant>| -> Vec<String> {
        tenants.into_iter().map(|tenant| tenant.name).collect()
    };
    assert_eq!(names(shared.list_tenants().unwrap()), ["acme"]);
    assert_eq!(names(crate::list_tenants(&url).unwrap()), ["acme"]);
    assert!(shared.get_tenant(crate::WARM_TENANT).unwrap().is_none());
    assert!(crate::get_tenant(&url, crate::WARM_TENANT)
        .unwrap()
        .is_none());
    assert!(shared
        .delete_tenant(crate::WARM_TENANT, crate::Keep::Seconds(0))
        .unwrap()
        .is_none());
    assert!(shared.restore_tenant(crate::WARM_TENANT).unwrap().is_none());
    assert!(shared.tenants_due_for_purge().unwrap().is_empty());
    // Nobody can make one, or purge one, by its name.
    assert!(shared
        .create_tenant(crate::WARM_TENANT, &json!({}))
        .is_err());
    assert!(crate::create_tenant(&url, crate::WARM_TENANT).is_err());
    assert!(crate::delete_tenant(&url, crate::WARM_TENANT).is_err());
    // The process that made it opens it as any tenant, with rows of its own that a purge removes.
    let warm = PostgresPersistence::open_tenant(&shared, crate::WARM_TENANT, 1).unwrap();
    assert!(warm.try_acquire_writer_lease().is_ok());
    warm.release_writer_lease();
    drop(warm);
    // Making it again removes what an earlier one left, and removing it leaves the tenants alone.
    shared.make_warm_tenant().unwrap();
    shared.remove_warm_tenant().unwrap();
    assert_eq!(shared.remove_warm_tenant().unwrap(), 0);
    assert!(PostgresPersistence::open_tenant(&shared, crate::WARM_TENANT, 1).is_err());
    assert_eq!(names(shared.list_tenants().unwrap()), ["acme"]);
}

/// A change to a tenant's settings, or a mark that something it keeps changed, moves the registry
/// (so every process looks again) and the tenant's own `updated_at` (so each knows it is that
/// tenant to look at), and touches no other tenant. A deleted tenant keeps what it has.
#[test]
fn a_tenants_settings_are_changed_in_the_registry_and_announced() {
    let Some(admin) = test_url("tenancy: change settings") else {
        return;
    };
    let url = shared(&admin, "tshset", &["acme", "other"]);
    let shared = connections(&operator_url(&url), 2);
    let before = shared.get_tenant("acme").unwrap().unwrap();
    let other = shared.get_tenant("other").unwrap().unwrap();
    let signature = shared.registry_signature().unwrap();
    let heard = shared.watch_registry();
    // Time moves on in the database, so the stamps differ.
    std::thread::sleep(Duration::from_millis(20));

    let settings = json!({"health_cards": {"enabled": true, "issuer": "https://cards.example"}});
    let changed = shared
        .update_tenant_settings(&before, &settings)
        .unwrap()
        .unwrap();
    assert_eq!(changed.settings, settings);
    assert_ne!(changed.updated_at, before.updated_at);
    assert_eq!(changed.created_at, before.created_at);
    assert_ne!(shared.registry_signature().unwrap(), signature);
    assert!(
        heard.wait(Duration::from_secs(5)),
        "the change was announced"
    );
    assert_eq!(shared.get_tenant("other").unwrap().unwrap(), other);

    // A change made to the tenant as it was before is not made: it would undo that one.
    let late = shared.update_tenant_settings(&before, &json!({"smart": true}));
    assert!(late.unwrap().is_none());
    assert_eq!(shared.get_tenant("acme").unwrap().unwrap(), changed);

    // A touch changes no setting and is announced all the same.
    std::thread::sleep(Duration::from_millis(20));
    let touched = shared.touch_tenant("acme").unwrap().unwrap();
    assert_eq!(touched.settings, settings);
    assert_ne!(touched.updated_at, changed.updated_at);
    assert!(
        heard.wait(Duration::from_secs(5)),
        "the touch was announced"
    );

    // No such tenant, and a deleted one, are left as they are.
    let nobody = crate::Tenant {
        name: "nobody".into(),
        ..other.clone()
    };
    for gone in [&nobody, &other] {
        if gone.name == "other" {
            shared
                .delete_tenant("other", crate::Keep::Seconds(3600))
                .unwrap();
        }
        let updated = shared.update_tenant_settings(gone, &settings).unwrap();
        assert!(updated.is_none(), "{}", gone.name);
    }
    assert!(shared.touch_tenant("nobody").unwrap().is_none());
    let deleted = shared.get_tenant("other").unwrap().unwrap();
    let again = shared.update_tenant_settings(&deleted, &settings).unwrap();
    assert!(again.is_none(), "deleted, whenever it was read");
    assert_eq!(shared.get_tenant("other").unwrap().unwrap(), deleted);
    assert_eq!(shared.touch_tenant("other").unwrap().unwrap(), deleted);
}

/// A database made by the release before the registry kept settings, holding tenants with rows,
/// is brought up to date by the first process that serves every tenant, and every tenant is
/// served as it was.
#[test]
fn upgrading_a_shared_database_keeps_every_tenant() {
    let Some(admin) = test_url("tenancy: upgrade") else {
        return;
    };
    crate::test_support::ensure_ordinary_role(&admin);
    let url = fresh_database(&admin, "tshupgrade");
    client(&url)
        .batch_execute(&format!(
            "ALTER DATABASE {} OWNER TO {}",
            crate::test_support::database_name(&url),
            crate::test_support::ORDINARY_ROLE
        ))
        .unwrap();
    let app = app_url(&url);
    // The layout of the release before: four migrations, no settings in the registry.
    let mut old = client(&app);
    crate::migrate::run(&mut old, &crate::migrate::SHARED_MIGRATIONS[..4]).unwrap();
    const N: usize = 5;
    let names: Vec<String> = (0..N).map(|n| format!("t{n}")).collect();
    for name in &names {
        old.execute("INSERT INTO refhir_tenants (name) VALUES ($1)", &[name])
            .unwrap();
        let tenant = crate::tenancy_tests::open_restricted(&url, name);
        tenant
            .write(&[doc("p", 1, name)], &[], ConflictStrategy::Error)
            .unwrap();
    }

    let shared = connections(&app, 2);
    let applied: i64 = client(&url)
        .query_one("SELECT max(version) FROM schema_migrations", &[])
        .unwrap()
        .get(0);
    assert_eq!(applied, crate::migrate::SHARED_MIGRATIONS.len() as i64);
    let tenants = shared.list_tenants().unwrap();
    assert_eq!(
        tenants
            .iter()
            .map(|tenant| tenant.name.clone())
            .collect::<Vec<_>>(),
        names
    );
    for tenant in &tenants {
        assert_eq!(tenant.settings, json!({}));
        assert!(!tenant.is_deleted());
        let served = PostgresPersistence::open_tenant(&shared, &tenant.name, 1).unwrap();
        assert_eq!(read_all(&served), std::slice::from_ref(&tenant.name));
    }
    // A second process finds nothing left to do.
    let _again = connections(&app, 1);
}

/// A process that serves every tenant may be pointed at an empty database: it gives it the shared
/// layout, with no tenants yet. One made without tenants it refuses.
#[test]
fn shared_connections_take_an_empty_database_and_refuse_a_classic_one() {
    let Some(admin) = test_url("tenancy: shared on empty") else {
        return;
    };
    let empty = fresh_database(&admin, "tshempty");
    let shared = connections(&empty, 1);
    assert!(shared.list_tenants().unwrap().is_empty());
    assert!(crate::holds_tenants(&empty).unwrap());

    let classic = fresh_database(&admin, "tshclassic");
    PostgresPersistence::connect(&classic).unwrap();
    let refused = SharedConnections::connect(&classic, &SharedOptions::default())
        .unwrap_err()
        .to_string();
    assert!(refused.contains("without tenants"), "{refused}");
}

/// What a tenant stores is measured from its own rows.
#[test]
fn storage_is_measured_per_tenant() {
    let Some(admin) = test_url("tenancy: storage") else {
        return;
    };
    let url = shared(&admin, "tshsize", &["big", "small"]);
    let shared = connections(&operator_url(&url), 2);
    let big = PostgresPersistence::open_tenant(&shared, "big", 1).unwrap();
    let small = PostgresPersistence::open_tenant(&shared, "small", 1).unwrap();
    // Text that does not compress, as Postgres would compress a repeated letter to nothing.
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let text: String = (0..10_000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            char::from(b'a' + (seed % 26) as u8)
        })
        .collect();
    for ts in 1..=20u64 {
        big.write(
            &[doc(&format!("p{ts}"), ts, &text)],
            &[],
            ConflictStrategy::Error,
        )
        .unwrap();
    }
    small
        .write(&[doc("p", 1, "y")], &[], ConflictStrategy::Error)
        .unwrap();
    // The same content in both tenants' stores is an object in each.
    let (one, two) = ("1".repeat(64), "2".repeat(64));
    big.write_binary_objects(&[(one.clone(), 5_000_000), (two.clone(), 7)], &[])
        .unwrap();
    small
        .write_binary_objects(&[(one.clone(), 9)], &[])
        .unwrap();
    let before = big.storage_usage().unwrap();
    assert_eq!((before.objects, before.object_bytes), (2, 5_000_007));
    assert_eq!(
        before.bytes(),
        before.document_bytes + before.index_bytes + 5_000_007
    );
    big.write_binary_objects(&[], &[one, two]).unwrap();
    let kept = small.storage_usage().unwrap();
    assert_eq!((kept.objects, kept.object_bytes), (1, 9));

    let big = big.storage_usage().unwrap();
    let small = small.storage_usage().unwrap();
    assert_eq!((big.objects, big.object_bytes), (0, 0));
    assert_eq!((big.documents, small.documents), (20, 1));
    assert!(big.bytes() > 20 * 1_000, "{big:?}");
    assert!(small.bytes() < 1_000, "{small:?}");
}

/// The disk a tenant takes is estimated from its own rows, so it is held to what Postgres says the
/// tables take: alone in a database, a tenant takes about all of them; beside another, the two add
/// up to about all of them; and when the larger is removed, the space its rows leave is not put on
/// the one that remains. The tolerance is a tenth where the tables hold no dead rows: the estimate
/// leaves out the pages above a B-tree's leaves, the free space map and the end of each last page,
/// and learns the width of rows from a sample.
#[test]
fn disk_is_estimated_per_tenant_from_its_own_rows() {
    use refhir_persistence::{AuditRow, GovernanceStore, PersistenceIndexEntry};

    let Some(admin) = test_url("tenancy: disk") else {
        return;
    };
    let url = shared(&admin, "tshdisk", &["large", "small", "idle"]);
    let pool = connections(&operator_url(&url), 2);
    let open = |name: &str| PostgresPersistence::open_tenant(&pool, name, 1).unwrap();
    let (large, small, idle) = (open("large"), open("small"), open("idle"));

    // Letters in no order, which neither compress nor arrive sorted.
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut letters = move |count: usize| -> String {
        (0..count)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                char::from(b'a' + (seed % 26) as u8)
            })
            .collect()
    };
    let fill = |tenant: &PostgresPersistence,
                letters: &mut dyn FnMut(usize) -> String,
                commits: u64,
                each: u64| {
        for ts in 1..=commits {
            let docs: Vec<_> = (0..each)
                .map(|_| doc(&letters(36), ts, &letters(600)))
                .collect();
            let rows: Vec<_> = docs
                .iter()
                .flat_map(|doc| ["code", "date", "subject", "_id"].map(|name| (doc, name)))
                .map(|(doc, name)| PersistenceIndexEntry {
                    ts: doc.ts,
                    index_id: refhir_types::IndexId::new(format!("Patient/{name}")),
                    key: letters(60).into_bytes(),
                    value: Some(doc.id.clone()),
                })
                .collect();
            tenant.write(&docs, &rows, ConflictStrategy::Error).unwrap();
        }
    };
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut on_disk = |then: &str| -> f64 {
        client.batch_execute(then).unwrap();
        client
            .batch_execute("VACUUM ANALYZE documents, indexes, audit_log")
            .unwrap();
        client
            .query_one(
                "SELECT (pg_total_relation_size('documents') + \
                 pg_total_relation_size('indexes'))::float8",
                &[],
            )
            .unwrap()
            .get(0)
    };
    let near = |estimate: u64, real: f64, off: f64| {
        let ratio = estimate as f64 / real;
        assert!((ratio - 1.0).abs() < off, "{estimate} for {real}: {ratio}");
    };

    // Enough of both kinds of row for their size to be learned from a sample.
    fill(&large, &mut letters, 100, 90);
    let real = on_disk("");
    let alone = large.disk_usage().unwrap();
    near(alone.records(), real, 0.1);
    assert!(alone.records() > large.storage_usage().unwrap().bytes());
    assert_eq!(idle.disk_usage().unwrap(), crate::DiskUsage::default());

    // Attachments are held out of line, and are counted, each once, though they are a few among
    // thousands of small rows of their type and those are sampled.
    for ts in 201..=203 {
        let binary = doc(&letters(36), ts, &letters(1_330_000));
        large
            .write(&[binary], &[], ConflictStrategy::Error)
            .unwrap();
    }
    let real = on_disk("");
    let with_binaries = large.disk_usage().unwrap();
    near(with_binaries.records(), real, 0.1);
    let added = with_binaries.records() - alone.records();
    near(added, 3.0 * 1_330_000.0, 0.1);

    fill(&small, &mut letters, 5, 40);
    let real = on_disk("");
    let beside = small.disk_usage().unwrap();
    let both = large.disk_usage().unwrap().records() + beside.records();
    near(both, real, 0.1);
    near(
        beside.records(),
        alone.records() as f64 * 200.0 / 9000.0,
        0.15,
    );

    // The audit trail is a figure of its own.
    let rows: Vec<AuditRow> = (0..5_000u64)
        .map(|at| AuditRow {
            ts_ms: 1_700_000_000_000 + at,
            request_id: letters(26),
            source: "rest".into(),
            action: "R".into(),
            subtype: "read".into(),
            status: 200,
            principal: "client:app".into(),
            resource_type: Some("Patient".into()),
            resource_id: Some(letters(36)),
            patient: (at % 2 == 0).then(|| format!("Patient/{}", letters(36))),
            ..AuditRow::default()
        })
        .collect();
    small.audit_append(&rows, None).unwrap();
    on_disk("");
    let audited = small.disk_usage().unwrap();
    assert_eq!(audited.records(), beside.records());
    assert_eq!((beside.audit, large.disk_usage().unwrap().audit), (0, 0));
    let trail: f64 = postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .query_one("SELECT pg_total_relation_size('audit_log')::float8", &[])
        .unwrap()
        .get(0);
    near(audited.audit, trail, 0.1);

    // The larger tenant's rows go. `VACUUM` leaves the tables nearly as large as they were.
    let real = on_disk(&format!(
        "DELETE FROM documents WHERE instance_id = {id}; DELETE FROM indexes WHERE instance_id = {id}",
        id = large.tenant_id().unwrap()
    ));
    let left = small.disk_usage().unwrap();
    assert!(real > 10.0 * left.records() as f64, "{left:?} of {real}");
    near(left.records(), beside.records() as f64, 0.2);
}

/// Every index on the tables that are measured is one the measurement knows, with these columns.
/// A migration that adds or changes one has to be put into `disk.rs` as well as here.
#[test]
fn every_index_of_a_tenants_rows_is_in_the_disk_estimate() {
    let Some(admin) = test_url("tenancy: disk indexes") else {
        return;
    };
    let url = shared(&admin, "tshdiskidx", &["a"]);
    let found: Vec<String> = postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .query(
            "SELECT regexp_replace(pg_get_indexdef(indexrelid), \
               '^CREATE (UNIQUE )?INDEX (\\w+) .*\\((.*)\\)$', '\\2: \\3') FROM pg_index \
             WHERE indrelid IN ('documents'::regclass, 'indexes'::regclass, 'audit_log'::regclass) \
             ORDER BY 1",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        found,
        [
            "audit_log_by_instance: instance_id, id",
            "audit_log_by_patient: instance_id, patient, id",
            "audit_log_by_principal: instance_id, principal, id",
            "audit_log_by_request: instance_id, request_id",
            "audit_log_by_resource: instance_id, resource_type, resource_id, id",
            "audit_log_by_ts: instance_id, ts",
            "audit_log_pkey: id",
            "documents_by_table_and_id: instance_id, table_id, id, ts",
            "documents_by_table_and_ts: instance_id, table_id, ts, id",
            "documents_pkey: instance_id, ts, table_id, id",
            "indexes_by_ts: instance_id, ts",
            "indexes_pkey: instance_id, index_id, key, ts",
        ]
    );
}

/// What a tenant of a shared pool says about the catalog it can share with others (the SQL behind
/// it reads instance 0 and the tenant's own rows, as the application's role): tenants holding the
/// same definitions say the same key and read the same rows, a tenant's own terminology or a
/// package of its own ends it, an expansion it changed is carried beside the shared copy, and a
/// database of another name says another key.
#[test]
fn tenants_of_one_pool_with_the_same_definitions_say_the_same_catalog() {
    use crate::tenancy_catalog_tests::{demo, install};
    use refhir_persistence::{ConformanceStore, ExpansionChange, NewTerminology};

    let Some(admin) = test_url("tenancy: shared catalog key") else {
        return;
    };
    let url = shared(&admin, "tshcat", &["a", "b", "c", "d"]);
    let pool = connections(&app_url(&url), 2);
    let open = |name: &str| PostgresPersistence::open_tenant(&pool, name, 1).unwrap();
    let (a, b, c, d) = (open("a"), open("b"), open("c"), open("d"));
    let package = demo("shared", "4.0.1");
    let (installed, _) = install(&a, &package, "sha-1").unwrap();
    install(&b, &package, "sha-1").unwrap();

    // Nothing shared yet for a tenant that has no package.
    assert!(c.shared_catalog().unwrap().is_none());
    let (ka, kb) = (
        a.shared_catalog().unwrap().expect("a shares"),
        b.shared_catalog().unwrap().expect("b shares"),
    );
    assert_eq!(ka.key, kb.key);
    let database = crate::test_support::database_name(&url);
    assert!(
        ka.key.contains(&database),
        "{} does not name the database {database}",
        ka.key
    );

    // What every tenant reads from it is the shared copy, whichever tenant it was made from.
    let url_0 = package.expansions[0].url.clone();
    let from_base = ka.source.load_expansion_json(installed.package_id, &url_0);
    assert_eq!(from_base.unwrap().as_deref(), Some(r#"{"expansion":0}"#));
    assert!(ka
        .source
        .load_expansion_json(installed.package_id, "http://example.org/none")
        .unwrap()
        .is_none());

    // The same package in another database says another key: the ids are each database's own.
    let other = shared(&admin, "tshcat2", &["a"]);
    let other_pool = connections(&app_url(&other), 2);
    let other_a = PostgresPersistence::open_tenant(&other_pool, "a", 1).unwrap();
    install(&other_a, &package, "sha-1").unwrap();
    let other_key = other_a.shared_catalog().unwrap().expect("shares").key;
    assert_ne!(other_key, ka.key);

    // A tenant that changed an expansion of the shared package says another key, and its source
    // answers with what it changed; the others' still answer with the shared copy.
    a.apply_expansions(&[ExpansionChange {
        package_id: installed.package_id,
        url: url_0.clone(),
        json: Some(r#"{"expansion":"changed by a"}"#.into()),
    }])
    .unwrap();
    let changed = a.shared_catalog().unwrap().expect("a still shares");
    assert_ne!(changed.key, kb.key);
    assert_eq!(
        changed
            .source
            .load_expansion_json(installed.package_id, &url_0)
            .unwrap()
            .as_deref(),
        Some(r#"{"expansion":"changed by a"}"#)
    );
    assert_eq!(
        b.shared_catalog().unwrap().unwrap().key,
        kb.key,
        "b's key changed with a's"
    );
    assert_eq!(
        b.shared_catalog()
            .unwrap()
            .unwrap()
            .source
            .load_expansion_json(installed.package_id, &url_0)
            .unwrap()
            .as_deref(),
        Some(r#"{"expansion":0}"#)
    );

    // A tenant's own terminology is not in the shared rows: what it shares is what it shared, and
    // the package that holds the rest is named beside it. A definition of its own, or a package, is
    // no longer something to add.
    install(&d, &package, "sha-1").unwrap();
    let before = d.shared_catalog().unwrap().expect("d shares");
    let local = d.ensure_local_package("4.0.1").unwrap();
    assert_eq!(d.shared_catalog().unwrap().expect("d shares").own, None);
    d.upsert_terminology(
        local,
        &NewTerminology {
            resource_type: "CodeSystem".into(),
            url: "http://example.org/d-own".into(),
            json: r#"{"resourceType":"CodeSystem"}"#.into(),
        },
    )
    .unwrap();
    let after = d.shared_catalog().unwrap().expect("d still shares");
    assert_eq!((after.key, after.own), (before.key, Some(local)));
    let rows = d.load_terminology_of(local).unwrap();
    assert_eq!(rows.len(), 1);
    postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .batch_execute(&format!(
            "INSERT INTO structure_definitions \
                 (instance_id, package_id, url, type_name, kind, is_abstract, json) \
             SELECT instance_id, package_id, 'http://example.org/own', 'Own', 'resource', 0, '{{}}' \
             FROM tenant_packages WHERE package_id = {local}"
        ))
        .unwrap();
    assert!(d.shared_catalog().unwrap().is_none());
}
