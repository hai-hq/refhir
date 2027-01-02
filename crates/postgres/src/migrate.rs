//! Applies the compiled-in schema migrations to a Postgres database.
//!
//! The rules, and what is recorded, are in `refhir_persistence::migrate`. Here: all pending
//! migrations run in one transaction, behind a transaction-scoped advisory lock, so two
//! processes starting together cannot both migrate: the second waits for the first, then finds
//! nothing left to do.

use postgres::{Client, GenericClient};
use refhir_persistence::migrate::{self, Adoption, AppliedMigration, Existing, Migration, Report};
use refhir_persistence::PersistError;

use crate::{connect_client, definite, off_runtime, ErrorText};

pub(crate) static MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "baseline",
        sql: include_str!("../migrations/0001_baseline.sql"),
    },
    Migration {
        version: 2,
        name: "governance",
        sql: include_str!("../migrations/0002_governance.sql"),
    },
    Migration {
        version: 3,
        name: "near_index",
        sql: include_str!("../migrations/0003_near_index.sql"),
    },
    Migration {
        version: 4,
        name: "audit_append_only",
        sql: include_str!("../migrations/0004_audit_append_only.sql"),
    },
    Migration {
        version: 5,
        name: "date_spans",
        sql: include_str!("../migrations/0005_date_spans.sql"),
    },
    Migration {
        version: 6,
        name: "composite_pairs",
        sql: include_str!("../migrations/0006_composite_pairs.sql"),
    },
    Migration {
        version: 7,
        name: "quantity_canonical",
        sql: include_str!("../migrations/0007_quantity_canonical.sql"),
    },
    Migration {
        version: 8,
        name: "feed_checkpoints",
        sql: include_str!("../migrations/0008_feed_checkpoints.sql"),
    },
    Migration {
        version: 9,
        name: "binary_objects",
        sql: include_str!("../migrations/0009_binary_objects.sql"),
    },
    Migration {
        version: 10,
        name: "history_by_table",
        sql: include_str!("../migrations/0010_history_by_table.sql"),
    },
    Migration {
        version: 11,
        name: "token_systems",
        sql: include_str!("../migrations/0011_token_systems.sql"),
    },
    Migration {
        version: 12,
        name: "quantity_systems",
        sql: include_str!("../migrations/0012_quantity_systems.sql"),
    },
    Migration {
        version: 13,
        name: "composite_units",
        sql: include_str!("../migrations/0013_composite_units.sql"),
    },
];

/// The same steps for a database in the shared tenant layout. A database has one stream or the
/// other for good; see `crate::tenant::Layout`.
pub(crate) static SHARED_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "baseline",
        sql: include_str!("../migrations-shared/0001_baseline.sql"),
    },
    Migration {
        version: 2,
        name: "governance",
        sql: include_str!("../migrations-shared/0002_governance.sql"),
    },
    Migration {
        version: 3,
        name: "row_security",
        sql: include_str!("../migrations-shared/0003_row_security.sql"),
    },
    Migration {
        version: 4,
        name: "near_index",
        sql: include_str!("../migrations-shared/0004_near_index.sql"),
    },
    Migration {
        version: 5,
        name: "tenant_registry",
        sql: include_str!("../migrations-shared/0005_tenant_registry.sql"),
    },
    Migration {
        version: 6,
        name: "audit_append_only",
        sql: include_str!("../migrations-shared/0006_audit_append_only.sql"),
    },
    Migration {
        version: 7,
        name: "shared_package_copies",
        sql: include_str!("../migrations-shared/0007_shared_package_copies.sql"),
    },
    Migration {
        version: 8,
        name: "date_spans",
        sql: include_str!("../migrations-shared/0008_date_spans.sql"),
    },
    Migration {
        version: 9,
        name: "composite_pairs",
        sql: include_str!("../migrations-shared/0009_composite_pairs.sql"),
    },
    Migration {
        version: 10,
        name: "shared_rows_in_place",
        sql: include_str!("../migrations-shared/0010_shared_rows_in_place.sql"),
    },
    Migration {
        version: 11,
        name: "quantity_canonical",
        sql: include_str!("../migrations-shared/0011_quantity_canonical.sql"),
    },
    Migration {
        version: 12,
        name: "feed_checkpoints",
        sql: include_str!("../migrations-shared/0012_feed_checkpoints.sql"),
    },
    Migration {
        version: 13,
        name: "binary_objects",
        sql: include_str!("../migrations-shared/0013_binary_objects.sql"),
    },
    Migration {
        version: 14,
        name: "history_by_table",
        sql: include_str!("../migrations-shared/0014_history_by_table.sql"),
    },
    Migration {
        version: 15,
        name: "audit_id_keys",
        sql: include_str!("../migrations-shared/0015_audit_id_keys.sql"),
    },
    Migration {
        version: 16,
        name: "token_systems",
        sql: include_str!("../migrations-shared/0016_token_systems.sql"),
    },
    Migration {
        version: 17,
        name: "tenant_phase",
        sql: include_str!("../migrations-shared/0017_tenant_phase.sql"),
    },
    Migration {
        version: 18,
        name: "quantity_systems",
        sql: include_str!("../migrations-shared/0018_quantity_systems.sql"),
    },
    Migration {
        version: 19,
        name: "composite_units",
        sql: include_str!("../migrations-shared/0019_composite_units.sql"),
    },
];

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version BIGINT PRIMARY KEY,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    checksum TEXT NOT NULL
)";

/// Held for the length of a migration transaction. (The key schema setup has always used.)
const MIGRATION_LOCK: i64 = 7428310;

/// `index_backfills` has the column a claim is recorded in. Tables made by an earlier release
/// lack it.
const HAS_CLAIM_COLUMN: &str = "EXISTS (SELECT 1 FROM information_schema.columns \
     WHERE table_name = 'index_backfills' AND column_name = 'claimed_epoch')";

/// `jobs` has the columns a lease is recorded in. A table made before jobs were leased lacks
/// them.
const HAS_JOB_LEASE_COLUMNS: &str = "(SELECT count(*) FROM information_schema.columns \
     WHERE table_name = 'jobs' AND column_name IN ('lease_owner', 'lease_until')) = 2";

/// An index that a failed concurrent build left behind exists but is not usable.
const HAS_INVALID_INDEX: &str = "EXISTS (SELECT 1 FROM pg_index i \
     JOIN pg_class c ON c.oid = i.indexrelid \
     WHERE c.relname = 'indexes_by_ts' AND NOT i.indisvalid)";

/// Longest a migration waits for a lock: the advisory lock another migrating process holds, or a
/// table lock held by an open transaction. Past it startup fails with an error instead of hanging.
const LOCK_TIMEOUT: &str = "120s";

/// How long a reader waits for the primary to migrate.
const WAIT_FOR_PRIMARY: std::time::Duration = std::time::Duration::from_secs(120);

/// Brings the database up to `known`, or fails and leaves it exactly as it was.
pub(crate) fn run(client: &mut Client, known: &'static [Migration]) -> Result<(), PersistError> {
    // A database that is current is decided from a plain read. Taking the lock, or running any
    // DDL (even `... IF NOT EXISTS` locks its table first), would stall a running primary's
    // writes whenever a standby, a replica or a restart connects.
    let applied = read_applied(client)?;
    if !applied.is_empty() && migrate::pending(known, &applied)?.is_empty() {
        return Ok(());
    }
    let mut tx = client.transaction().map_err(definite)?;
    // Before anything is created: concurrent `CREATE TABLE IF NOT EXISTS` can still collide.
    tx.batch_execute(&format!(
        "SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'; SELECT pg_advisory_xact_lock({MIGRATION_LOCK})"
    ))
    .map_err(|err| {
        definite(format!(
            "could not take the schema migration lock within {LOCK_TIMEOUT}: {}",
            err.error_text()
        ))
    })?;
    tx.batch_execute(CREATE_TABLE).map_err(definite)?;
    // Decided again under the lock: another process may have just done it.
    let applied = read_applied(&mut tx)?;
    let held = if applied.is_empty() {
        existing(&mut tx)?
    } else {
        Existing::Complete // not consulted once versions are recorded
    };
    let plan = migrate::plan(known, &applied, held)?;
    match plan.adoption {
        Adoption::No => {}
        Adoption::Record => record(&mut tx, &known[0])?,
        Adoption::CompleteThenRecord => {
            complete_older_schema(&mut tx, &known[0])?;
            record(&mut tx, &known[0])?;
        }
    }
    for migration in plan.run {
        tx.batch_execute(migration.sql).map_err(|err| {
            definite(format!(
                "schema migration {} ({}) failed: {}; the database is unchanged",
                migration.version,
                migration.name,
                err.error_text()
            ))
        })?;
        record(&mut tx, migration)?;
    }
    tx.commit().map_err(definite)
}

fn record(tx: &mut impl GenericClient, migration: &Migration) -> Result<(), PersistError> {
    tx.execute(
        "INSERT INTO schema_migrations (version, checksum) VALUES ($1, $2)",
        &[&migration.version, &migration.checksum()],
    )
    .map_err(definite)?;
    Ok(())
}

/// What every earlier release did at every start: create what is missing, add the columns it
/// grew later (the baseline's `ADD COLUMN IF NOT EXISTS`). Only ever adds. Only reached for a
/// database that lacks something, because these statements lock the tables they name.
fn complete_older_schema(
    tx: &mut impl GenericClient,
    baseline: &Migration,
) -> Result<(), PersistError> {
    // A build that died may have left `indexes_by_ts` behind unusable, and `IF NOT EXISTS`
    // would then keep it.
    let invalid: bool = tx
        .query_one(&format!("SELECT {HAS_INVALID_INDEX}"), &[])
        .map_err(definite)?
        .get(0);
    if invalid {
        tx.batch_execute("DROP INDEX IF EXISTS indexes_by_ts")
            .map_err(definite)?;
    }
    tx.batch_execute(baseline.sql).map_err(definite)
}

fn read_applied(client: &mut impl GenericClient) -> Result<Vec<AppliedMigration>, PersistError> {
    let exists: bool = client
        .query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])
        .map_err(definite)?
        .get(0);
    if !exists {
        return Ok(Vec::new());
    }
    let rows = client
        .query(
            r#"SELECT version,
                      to_char(applied_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"'),
                      checksum
               FROM schema_migrations ORDER BY version"#,
            &[],
        )
        .map_err(definite)?;
    Ok(rows
        .iter()
        .map(|row| AppliedMigration {
            version: row.get(0),
            applied_at: row.get(1),
            checksum: row.get(2),
        })
        .collect())
}

/// What an unversioned database holds, judged against version 1.
fn existing(client: &mut impl GenericClient) -> Result<Existing, PersistError> {
    let objects: Vec<&str> = migrate::BASELINE_OBJECTS.to_vec();
    let any: bool = client
        .query_one(
            "SELECT COALESCE(bool_or(to_regclass(object) IS NOT NULL), false) \
             FROM unnest($1::text[]) AS object",
            &[&objects],
        )
        .map_err(definite)?
        .get(0);
    if !any {
        return Ok(Existing::Empty);
    }
    let complete: bool = client
        .query_one(
            &format!(
                "SELECT COALESCE((SELECT bool_and(to_regclass(object) IS NOT NULL) \
                                  FROM unnest($1::text[]) AS object), false) \
                        AND {HAS_CLAIM_COLUMN} AND {HAS_JOB_LEASE_COLUMNS} \
                        AND NOT {HAS_INVALID_INDEX}"
            ),
            &[&objects],
        )
        .map_err(definite)?
        .get(0);
    Ok(if complete {
        Existing::Complete
    } else {
        Existing::Partial
    })
}

/// For a process that never runs DDL (a replica): waits until the primary has migrated the
/// database to what this build knows, or the database already has that schema unversioned. A database ahead of this build is refused at once, not
/// waited on.
pub(crate) fn wait_until_current(
    client: &mut Client,
    known: &'static [Migration],
) -> Result<(), PersistError> {
    let deadline = std::time::Instant::now() + WAIT_FOR_PRIMARY;
    loop {
        let applied = read_applied(client)?;
        // A database that has the whole current schema but was never versioned (its primary
        // still runs the previous release) is usable as it is; only a missing or older one waits.
        let held = if applied.is_empty() {
            existing(client)?
        } else {
            Existing::Complete
        };
        let plan = migrate::plan(known, &applied, held)?;
        if plan.adoption != Adoption::CompleteThenRecord && plan.run.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(PersistError::Definite(format!(
                "the database is at schema version {}, but this build needs {}; start the \
                 primary first, which applies the migrations",
                applied.len(),
                known.len()
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// What the database at `url` holds and what startup would do to it, without changing it. A
/// database in the shared tenant layout is judged against the shared migrations.
pub fn migration_report(url: &str) -> Result<Report, PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        if crate::tenant::detect_layout(&mut client)? == crate::tenant::Layout::Shared {
            return Ok(Report::new(
                SHARED_MIGRATIONS,
                read_applied(&mut client)?,
                Existing::Complete,
            ));
        }
        Ok(Report::new(
            MIGRATIONS,
            read_applied(&mut client)?,
            existing(&mut client)?,
        ))
    })
}

/// Brings the database at `url` to the schema this build knows, as startup would, and returns.
/// For a deployment that migrates as the role owning the tables and serves as another: the
/// server, connecting as a role that may not change the schema, finds nothing to do. A database
/// in the shared tenant layout gets the shared migrations; an empty one, the classic schema.
pub fn apply_migrations(url: &str) -> Result<(), PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        let known = if crate::tenant::detect_layout(&mut client)? == crate::tenant::Layout::Shared {
            SHARED_MIGRATIONS
        } else {
            MIGRATIONS
        };
        run(&mut client, known)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{fresh_database, test_url};
    use crate::{ConnectOptions, PostgresPersistence};
    use postgres::NoTls;

    fn connect(url: &str) -> Client {
        Client::connect(url, NoTls).expect("connect")
    }

    fn versions(client: &mut Client) -> Vec<i64> {
        read_applied(client)
            .unwrap()
            .iter()
            .map(|row| row.version)
            .collect()
    }

    fn exists(client: &mut Client, name: &str) -> bool {
        client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&name])
            .unwrap()
            .get(0)
    }

    fn index_is_valid(client: &mut Client) -> bool {
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 WHERE c.relname = 'indexes_by_ts' AND i.indisvalid)",
                &[],
            )
            .unwrap()
            .get(0)
    }

    /// Migration 1 is applied to databases that cannot be changed afterwards, and every one of
    /// them records this checksum. If this fails you edited the baseline file: revert it and
    /// add a new migration instead.
    #[test]
    fn the_baseline_is_frozen() {
        migrate::assert_well_formed(MIGRATIONS);
        assert_eq!(
            MIGRATIONS[0].checksum(),
            "0340e5ffad094dc9569da5aed0a1a90c9d61b4e8a69bf51af11ec930bc0850e3",
            "migration 1 was edited"
        );
    }

    /// Migration 2 is pinned like the baseline, from the first release that carries it.
    #[test]
    fn the_governance_migration_is_frozen() {
        assert_eq!(MIGRATIONS[1].name, "governance");
        assert_eq!(
            MIGRATIONS[1].checksum(),
            "97715d421cbf6d3fe408d5ae921b2735b36b30c56ac7d1f70c8ddce2c7a6ca44",
            "migration 2 was edited"
        );
    }

    /// Version 5 of the shared stream is pinned from the release that carries it: every shared
    /// database that applied it records this checksum.
    #[test]
    fn the_tenant_registry_migration_is_frozen() {
        assert_eq!(SHARED_MIGRATIONS[4].name, "tenant_registry");
        assert_eq!(
            SHARED_MIGRATIONS[4].checksum(),
            "37a7ed170019749355cf8eb447b328965f2897dd4209b76e28e988419e4390fb",
            "shared migration 5 was edited"
        );
    }

    #[test]
    fn a_database_at_the_baseline_gets_the_governance_tables_and_keeps_what_it_held() {
        let Some(admin) = test_url("postgres migrations: baseline to governance") else {
            return;
        };
        let url = fresh_database(&admin, "mgovernance");
        let mut client = connect(&url);
        run(&mut client, &MIGRATIONS[..1]).unwrap();
        client
            .batch_execute("INSERT INTO persistence_globals (key, json_value) VALUES ('kept', '1')")
            .unwrap();
        assert_eq!(versions(&mut client), [1]);
        assert!(!exists(&mut client, "audit_log"));

        PostgresPersistence::connect(&url).unwrap();
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        for table in [
            "usage_daily",
            "request_log",
            "governance_members",
            "audit_log",
        ] {
            assert!(exists(&mut client, table), "{table}");
        }
        let kept: String = client
            .query_one(
                "SELECT json_value FROM persistence_globals WHERE key = 'kept'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(kept, "1");
    }

    #[test]
    fn a_new_database_gets_the_baseline_and_a_record_of_it() {
        let Some(admin) = test_url("postgres migrations: new database") else {
            return;
        };
        let url = fresh_database(&admin, "mnew");
        PostgresPersistence::connect(&url).unwrap();
        let mut client = connect(&url);
        let applied = read_applied(&mut client).unwrap();
        assert_eq!(applied.len(), 13);
        assert_eq!(applied[0].version, 1);
        assert_eq!(applied[0].checksum, MIGRATIONS[0].checksum());
        assert!(
            applied[0].applied_at.ends_with('Z'),
            "{}",
            applied[0].applied_at
        );
        // The list of objects used to recognise an old database is what the SQL creates, and
        // the timestamp index is built, valid, in the same transaction.
        assert_eq!(existing(&mut client).unwrap(), Existing::Complete);
        assert!(index_is_valid(&mut client));
        // Connecting again changes nothing.
        PostgresPersistence::connect(&url).unwrap();
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
    }

    #[test]
    fn an_unversioned_database_with_the_current_tables_is_adopted_without_rerunning() {
        let Some(admin) = test_url("postgres migrations: adoption") else {
            return;
        };
        let url = fresh_database(&admin, "madopt");
        let mut client = connect(&url);
        // What the last unversioned release left behind, with data in it.
        client.batch_execute(MIGRATIONS[0].sql).unwrap();
        client
            .batch_execute("INSERT INTO persistence_globals (key, json_value) VALUES ('kept', '1')")
            .unwrap();
        assert!(!exists(&mut client, "schema_migrations"));
        let report = migration_report(&url).unwrap();
        assert_eq!(report.existing, Existing::Complete);
        assert!(report.render(false).contains("without running it"));
        assert!(
            !exists(&mut client, "schema_migrations"),
            "a report created the table"
        );

        // Re-running the baseline would take an exclusive lock on `jobs` (ADD COLUMN IF NOT
        // EXISTS does, even when the column is there) and wait for this open write. Adoption
        // must not touch the existing tables at all.
        client
            .batch_execute(
                "BEGIN; INSERT INTO jobs (id, kind, status, request, created_at) \
                 VALUES ('j', 'export', 'running', '{}', 5)",
            )
            .unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let other = url.clone();
        std::thread::spawn(move || {
            let _ = done.send(PostgresPersistence::connect(&other).map(|_| ()));
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("adoption waited for a lock: it re-ran the baseline")
            .unwrap();
        client.batch_execute("COMMIT").unwrap();

        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert_eq!(
            read_applied(&mut client).unwrap()[0].checksum,
            MIGRATIONS[0].checksum()
        );
        let kept: String = client
            .query_one(
                "SELECT json_value FROM persistence_globals WHERE key = 'kept'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(kept, "1");
    }

    #[test]
    fn an_unversioned_database_from_an_older_release_is_completed_then_recorded() {
        let Some(admin) = test_url("postgres migrations: older release") else {
            return;
        };
        let url = fresh_database(&admin, "molder");
        let mut client = connect(&url);
        // `index_backfills` before claims, with a job in it, and nothing else.
        client
            .batch_execute(
                "CREATE TABLE index_backfills (
                    id BIGSERIAL PRIMARY KEY,
                    package_id BIGINT NOT NULL,
                    watermark_ts BIGINT NOT NULL,
                    tablet TEXT NOT NULL,
                    cursor_id TEXT,
                    done INTEGER NOT NULL
                );
                INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done)
                VALUES (1, 7, 'Patient', 'p3', 0);",
            )
            .unwrap();
        assert_eq!(migration_report(&url).unwrap().existing, Existing::Partial);
        PostgresPersistence::connect(&url).unwrap();
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert_eq!(existing(&mut client).unwrap(), Existing::Complete);
        let cursor: String = client
            .query_one("SELECT cursor_id FROM index_backfills", &[])
            .unwrap()
            .get(0);
        assert_eq!(cursor, "p3");
    }

    #[test]
    fn an_unusable_timestamp_index_from_an_older_release_is_replaced() {
        let Some(admin) = test_url("postgres migrations: invalid index") else {
            return;
        };
        let url = fresh_database(&admin, "minvalid");
        let mut client = connect(&url);
        client.batch_execute(MIGRATIONS[0].sql).unwrap();
        // What a concurrent build that died leaves behind. Needs a role that may edit the
        // catalog; without one there is nothing to test here.
        if client
            .batch_execute(
                "UPDATE pg_index SET indisvalid = false \
                 WHERE indexrelid = 'indexes_by_ts'::regclass",
            )
            .is_err()
        {
            eprintln!("role cannot edit pg_index, skipping");
            return;
        }
        assert!(!index_is_valid(&mut client));
        assert_eq!(existing(&mut client).unwrap(), Existing::Partial);
        PostgresPersistence::connect(&url).unwrap();
        assert!(index_is_valid(&mut client));
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
    }

    #[test]
    fn a_database_from_a_newer_version_refuses_to_start_and_is_left_alone() {
        let Some(admin) = test_url("postgres migrations: newer database") else {
            return;
        };
        let url = fresh_database(&admin, "mnewer");
        PostgresPersistence::connect(&url).unwrap();
        let mut client = connect(&url);
        client
            .execute(
                "INSERT INTO schema_migrations (version, checksum) VALUES (14, 'from-the-future')",
                &[],
            )
            .unwrap();

        let err = match PostgresPersistence::connect(&url) {
            Ok(_) => panic!("a database from a newer version was opened"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("schema version 14"), "{err}");
        assert!(err.contains("newer ReFHIR"), "{err}");

        // A replica refuses at once too, instead of waiting for a primary that cannot help.
        let started = std::time::Instant::now();
        let options = ConnectOptions {
            pool_size: 1,
            create_schema: false,
            ..ConnectOptions::default()
        };
        assert!(PostgresPersistence::connect_with(&url, &options).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        assert!(!migration_report(&url).unwrap().can_start());
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            "nothing was written"
        );
    }

    #[test]
    fn a_database_whose_applied_migration_was_edited_refuses_to_start() {
        let Some(admin) = test_url("postgres migrations: edited migration") else {
            return;
        };
        let url = fresh_database(&admin, "medited");
        PostgresPersistence::connect(&url).unwrap();
        connect(&url)
            .batch_execute("UPDATE schema_migrations SET checksum = 'other'")
            .unwrap();
        let err = match PostgresPersistence::connect(&url) {
            Ok(_) => panic!("opened with a different checksum"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("checksum"), "{err}");
    }

    static FAILING: [Migration; 14] = [
        Migration {
            version: 1,
            name: "baseline",
            sql: include_str!("../migrations/0001_baseline.sql"),
        },
        Migration {
            version: 2,
            name: "governance",
            sql: include_str!("../migrations/0002_governance.sql"),
        },
        Migration {
            version: 3,
            name: "near_index",
            sql: include_str!("../migrations/0003_near_index.sql"),
        },
        Migration {
            version: 4,
            name: "audit_append_only",
            sql: include_str!("../migrations/0004_audit_append_only.sql"),
        },
        Migration {
            version: 5,
            name: "date_spans",
            sql: include_str!("../migrations/0005_date_spans.sql"),
        },
        Migration {
            version: 6,
            name: "composite_pairs",
            sql: include_str!("../migrations/0006_composite_pairs.sql"),
        },
        Migration {
            version: 7,
            name: "quantity_canonical",
            sql: include_str!("../migrations/0007_quantity_canonical.sql"),
        },
        Migration {
            version: 8,
            name: "feed_checkpoints",
            sql: include_str!("../migrations/0008_feed_checkpoints.sql"),
        },
        Migration {
            version: 9,
            name: "binary_objects",
            sql: include_str!("../migrations/0009_binary_objects.sql"),
        },
        Migration {
            version: 10,
            name: "history_by_table",
            sql: include_str!("../migrations/0010_history_by_table.sql"),
        },
        Migration {
            version: 11,
            name: "token_systems",
            sql: include_str!("../migrations/0011_token_systems.sql"),
        },
        Migration {
            version: 12,
            name: "quantity_systems",
            sql: include_str!("../migrations/0012_quantity_systems.sql"),
        },
        Migration {
            version: 13,
            name: "composite_units",
            sql: include_str!("../migrations/0013_composite_units.sql"),
        },
        Migration {
            version: 14,
            name: "half_done",
            // The table is created, then the second statement fails.
            sql: "CREATE TABLE half_done (x INTEGER); INSERT INTO no_such_table VALUES (1);",
        },
    ];

    #[test]
    fn a_failed_migration_rolls_everything_back() {
        let Some(admin) = test_url("postgres migrations: rollback") else {
            return;
        };
        // On a new database the baseline goes with it: all pending migrations are one
        // transaction, so there is no state in between.
        let url = fresh_database(&admin, "mfail");
        let mut client = connect(&url);
        let err = run(&mut client, &FAILING).unwrap_err().to_string();
        assert!(err.contains("migration 14 (half_done) failed"), "{err}");
        assert!(err.contains("no_such_table"), "{err}");
        assert!(!exists(&mut client, "half_done"));
        assert!(!exists(&mut client, "documents"));
        assert!(!exists(&mut client, "schema_migrations"));

        // On a database already at version 1 the earlier work is kept and the failed one is not.
        run(&mut client, MIGRATIONS).unwrap();
        assert!(run(&mut client, &FAILING).is_err());
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert!(!exists(&mut client, "half_done"));
        assert!(exists(&mut client, "documents"));
        // And the connection is usable afterwards: the failed transaction did not wedge it.
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
    }

    static WITH_SECOND: [Migration; 14] = [
        Migration {
            version: 1,
            name: "baseline",
            sql: include_str!("../migrations/0001_baseline.sql"),
        },
        Migration {
            version: 2,
            name: "governance",
            sql: include_str!("../migrations/0002_governance.sql"),
        },
        Migration {
            version: 3,
            name: "near_index",
            sql: include_str!("../migrations/0003_near_index.sql"),
        },
        Migration {
            version: 4,
            name: "audit_append_only",
            sql: include_str!("../migrations/0004_audit_append_only.sql"),
        },
        Migration {
            version: 5,
            name: "date_spans",
            sql: include_str!("../migrations/0005_date_spans.sql"),
        },
        Migration {
            version: 6,
            name: "composite_pairs",
            sql: include_str!("../migrations/0006_composite_pairs.sql"),
        },
        Migration {
            version: 7,
            name: "quantity_canonical",
            sql: include_str!("../migrations/0007_quantity_canonical.sql"),
        },
        Migration {
            version: 8,
            name: "feed_checkpoints",
            sql: include_str!("../migrations/0008_feed_checkpoints.sql"),
        },
        Migration {
            version: 9,
            name: "binary_objects",
            sql: include_str!("../migrations/0009_binary_objects.sql"),
        },
        Migration {
            version: 10,
            name: "history_by_table",
            sql: include_str!("../migrations/0010_history_by_table.sql"),
        },
        Migration {
            version: 11,
            name: "token_systems",
            sql: include_str!("../migrations/0011_token_systems.sql"),
        },
        Migration {
            version: 12,
            name: "quantity_systems",
            sql: include_str!("../migrations/0012_quantity_systems.sql"),
        },
        Migration {
            version: 13,
            name: "composite_units",
            sql: include_str!("../migrations/0013_composite_units.sql"),
        },
        Migration {
            version: 14,
            name: "probe",
            // Not idempotent: a second run is an error.
            sql: "CREATE TABLE probe (n INTEGER); INSERT INTO probe VALUES (1);",
        },
    ];

    /// Runs `run` on `threads` connections at the same instant.
    fn run_together(url: &str, threads: usize) -> Vec<Result<(), PersistError>> {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let url = url.to_string();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut client = Client::connect(&url, NoTls).unwrap();
                    barrier.wait();
                    run(&mut client, &WITH_SECOND)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    }

    #[test]
    fn processes_starting_at_once_on_a_new_database_migrate_it_once() {
        let Some(admin) = test_url("postgres migrations: concurrent start") else {
            return;
        };
        let url = fresh_database(&admin, "mtogether");
        for result in run_together(&url, 8) {
            result.expect("every process gets through");
        }
        let mut client = connect(&url);
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]
        );
        let rows: i64 = client
            .query_one("SELECT COUNT(*) FROM probe", &[])
            .unwrap()
            .get(0);
        assert_eq!(rows, 1, "the second migration ran once");
        assert!(index_is_valid(&mut client));
    }

    #[test]
    fn processes_starting_at_once_on_an_unversioned_database_adopt_it_once() {
        let Some(admin) = test_url("postgres migrations: concurrent adoption") else {
            return;
        };
        let url = fresh_database(&admin, "mtogetheradopt");
        let mut client = connect(&url);
        client.batch_execute(MIGRATIONS[0].sql).unwrap();
        for result in run_together(&url, 8) {
            result.expect("every process gets through");
        }
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]
        );
        let rows: i64 = client
            .query_one("SELECT COUNT(*) FROM probe", &[])
            .unwrap()
            .get(0);
        assert_eq!(rows, 1);
    }

    #[test]
    fn a_process_waiting_on_the_lock_does_not_block_the_migration_it_waits_for() {
        let Some(admin) = test_url("postgres migrations: lock holder") else {
            return;
        };
        // A process holding the advisory lock (as another migrating process would) makes a
        // starter wait; it proceeds once the lock is released, and does not fail.
        let url = fresh_database(&admin, "mlock");
        let mut holder = connect(&url);
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT pg_advisory_xact_lock({MIGRATION_LOCK})"
            ))
            .unwrap();
        let waiter_url = url.clone();
        let waiter = std::thread::spawn(move || {
            let mut client = Client::connect(&waiter_url, NoTls).unwrap();
            run(&mut client, MIGRATIONS)
        });
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert!(
            !waiter.is_finished(),
            "the starter did not wait for the lock"
        );
        holder.batch_execute("COMMIT").unwrap();
        waiter.join().unwrap().unwrap();
        assert_eq!(
            versions(&mut holder),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
    }

    #[test]
    fn a_replica_starts_on_a_complete_unversioned_database_but_waits_for_a_partial_one() {
        let Some(admin) = test_url("postgres migrations: replica on unversioned") else {
            return;
        };
        let options = ConnectOptions {
            pool_size: 1,
            create_schema: false,
            ..ConnectOptions::default()
        };
        // Its primary still runs the previous release: every table, no schema_migrations.
        let complete = fresh_database(&admin, "mreplicaok");
        connect(&complete).batch_execute(MIGRATIONS[0].sql).unwrap();
        // A build that knows only the baseline finds that usable as it is.
        wait_until_current(&mut connect(&complete), &MIGRATIONS[..1]).expect("usable as it is");
        assert!(
            !exists(&mut connect(&complete), "schema_migrations"),
            "a replica ran DDL"
        );
        // This build knows a later migration too, which only a primary applies: the replica
        // waits for it, and does not run it itself.
        let url = complete.clone();
        let replica_options = options.clone();
        let behind = std::thread::spawn(move || {
            PostgresPersistence::connect_with(&url, &replica_options).map(|_| ())
        });
        std::thread::sleep(std::time::Duration::from_millis(1200));
        assert!(!behind.is_finished(), "a replica started without version 2");
        assert!(!exists(&mut connect(&complete), "audit_log"));
        PostgresPersistence::connect(&complete).unwrap();
        behind
            .join()
            .unwrap()
            .expect("starts once the primary has migrated");

        // An older schema is not usable yet: it waits for the primary to complete it.
        let partial = fresh_database(&admin, "mreplicawait");
        connect(&partial)
            .batch_execute(
                "CREATE TABLE index_backfills (id BIGSERIAL PRIMARY KEY, package_id BIGINT NOT NULL, \
                 watermark_ts BIGINT NOT NULL, tablet TEXT NOT NULL, cursor_id TEXT, \
                 done INTEGER NOT NULL)",
            )
            .unwrap();
        let url = partial.clone();
        let waiting = std::thread::spawn(move || {
            PostgresPersistence::connect_with(&url, &options).map(|_| ())
        });
        std::thread::sleep(std::time::Duration::from_millis(1200));
        assert!(
            !waiting.is_finished(),
            "a replica started on a partial schema"
        );
        PostgresPersistence::connect(&partial).unwrap();
        waiting
            .join()
            .unwrap()
            .expect("starts once the primary has migrated");
    }

    /// (parameters, jobs) as text, one line each, for the near-index tests. A shared database
    /// puts the tenant first on every line.
    fn near_dump(client: &mut Client, shared: bool) -> (Vec<String>, Vec<String>) {
        let tenant = if shared {
            "instance_id::text || ' ' || "
        } else {
            ""
        };
        let same_tenant = if shared {
            "AND p.instance_id = b.instance_id"
        } else {
            ""
        };
        let lines = |client: &mut Client, sql: String| -> Vec<String> {
            client
                .query(&sql, &[])
                .unwrap()
                .iter()
                .map(|row| row.get::<_, String>(0))
                .collect()
        };
        let parameters = lines(
            client,
            format!(
                "SELECT {tenant}package_id::text || ' ' || url || ' ' || status \
                 FROM search_parameters ORDER BY 1"
            ),
        );
        let jobs = lines(
            client,
            format!(
                "SELECT {}'job ' || b.id || ' package ' || b.package_id || ' ' || b.tablet \
                        || ' watermark ' || b.watermark_ts || ' cursor ' \
                        || COALESCE(b.cursor_id, '-') || ' done ' || b.done || ' epoch ' \
                        || COALESCE(b.claimed_epoch::text, '-') || ' urls ' \
                        || COALESCE((SELECT string_agg(p.url, ',' ORDER BY p.url) \
                                     FROM backfill_parameter p \
                                     WHERE p.backfill_id = b.id {same_tenant}), '') \
                 FROM index_backfills b ORDER BY b.id",
                if shared {
                    "b.instance_id::text || ' ' || "
                } else {
                    ""
                }
            ),
        );
        (parameters, jobs)
    }

    /// The rows of a database that has the baseline and a half-built install: `near` of two
    /// packages that is ready, one that is pending with a job under way, a parameter of another
    /// name, and two documents. For the instance `tenant` when there is one.
    fn near_fixtures(tenant: Option<i32>) -> String {
        let (column, value) = match tenant {
            Some(id) => ("instance_id, ".to_string(), format!("{id}, ")),
            None => (String::new(), String::new()),
        };
        format!(
            "INSERT INTO search_parameters ({column}package_id, url, base, code, param_type, \
                 expression, status, json) VALUES \
                 ({value}1, 'u/near', 'Location', 'near', 'special', NULL, 'ready', '{{}}'), \
                 ({value}1, 'u/name', 'Location', 'name', 'string', NULL, 'ready', '{{}}'), \
                 ({value}2, 'u/near', 'Location', 'near', 'special', NULL, 'ready', '{{}}'), \
                 ({value}3, 'u/near', 'Location', 'near', 'special', NULL, 'pending', '{{}}'), \
                 ({value}3, 'u/other', 'Patient', 'name', 'string', NULL, 'pending', '{{}}'); \
             INSERT INTO documents ({column}id, ts, table_id, json_value, deleted, prev_ts) VALUES \
                 ({value}'\\x6c31', 9, '\\x4c', '{{}}', 0, NULL), \
                 ({value}'\\x6c32', 12, '\\x4c', '{{}}', 0, NULL);"
        )
    }

    const NEAR_PARAMETERS: [&str; 5] = [
        "1 u/name ready",
        "1 u/near pending",
        "2 u/near pending",
        "3 u/near pending",
        "3 u/other pending",
    ];

    #[test]
    fn a_ready_near_parameter_goes_back_to_pending_with_a_backfill_for_its_type() {
        let Some(admin) = test_url("postgres migrations: near index") else {
            return;
        };
        let url = fresh_database(&admin, "mnear");
        let mut client = connect(&url);
        run(&mut client, &MIGRATIONS[..2]).unwrap();
        client.batch_execute(&near_fixtures(None)).unwrap();
        // The job that was under way when the old release stopped.
        client
            .batch_execute(
                "INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done, \
                     claimed_epoch) VALUES (3, 4, 'Location', 'l2', 0, 7); \
                 INSERT INTO backfill_parameter (backfill_id, url) VALUES (1, 'u/near')",
            )
            .unwrap();

        run(&mut client, MIGRATIONS).unwrap();

        let (parameters, jobs) = near_dump(&mut client, false);
        // What was ready and is `near` waits for its index; nothing else changed.
        assert_eq!(parameters, NEAR_PARAMETERS);
        // The job that was there is as it was. One new job for each package whose `near` was
        // ready, with the newest document as its watermark, and only `near` to mark ready.
        assert_eq!(
            jobs,
            [
                "job 1 package 3 Location watermark 4 cursor l2 done 0 epoch 7 urls u/near",
                "job 2 package 1 Location watermark 12 cursor - done 0 epoch - urls u/near",
                "job 3 package 2 Location watermark 12 cursor - done 0 epoch - urls u/near",
            ]
        );
        assert_eq!(
            versions(&mut client),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
    }

    #[test]
    fn a_database_with_no_near_parameter_is_not_touched_by_the_near_index_migration() {
        let Some(admin) = test_url("postgres migrations: no near parameter") else {
            return;
        };
        let url = fresh_database(&admin, "mnonear");
        let mut client = connect(&url);
        run(&mut client, &MIGRATIONS[..2]).unwrap();
        client
            .batch_execute(
                "INSERT INTO search_parameters (package_id, url, base, code, param_type, \
                     expression, status, json) \
                 VALUES (1, 'u/name', 'Location', 'name', 'string', NULL, 'ready', '{}')",
            )
            .unwrap();
        run(&mut client, MIGRATIONS).unwrap();
        assert_eq!(
            near_dump(&mut client, false),
            (vec!["1 u/name ready".to_string()], Vec::new())
        );
    }

    /// The date-span tests' rows: a `date` that is ready for two types, one that is pending, a
    /// parameter of another type, and a document. For the instance `tenant` when there is one.
    fn date_fixtures(tenant: Option<i32>) -> String {
        let (column, value) = match tenant {
            Some(id) => ("instance_id, ".to_string(), format!("{id}, ")),
            None => (String::new(), String::new()),
        };
        format!(
            "INSERT INTO search_parameters ({column}package_id, url, base, code, param_type, \
                 expression, status, json) VALUES \
                 ({value}1, 'u/date', 'Observation', 'date', 'date', NULL, 'ready', '{{}}'), \
                 ({value}1, 'u/date', 'Encounter', 'date', 'date', NULL, 'ready', '{{}}'), \
                 ({value}1, 'u/code', 'Observation', 'code', 'token', NULL, 'ready', '{{}}'), \
                 ({value}2, 'u/birth', 'Patient', 'birthdate', 'date', NULL, 'pending', '{{}}'); \
             INSERT INTO documents ({column}id, ts, table_id, json_value, deleted, prev_ts) VALUES \
                 ({value}'\\x6f31', 9, '\\x4f', '{{}}', 0, NULL);"
        )
    }

    const DATE_PARAMETERS: [&str; 4] = [
        "1 u/code ready",
        "1 u/date pending",
        "1 u/date pending",
        "2 u/birth pending",
    ];

    const DATE_JOBS: [&str; 2] = [
        "package 1 Encounter watermark 9 cursor - done 0 epoch - urls u/date",
        "package 1 Observation watermark 9 cursor - done 0 epoch - urls u/date",
    ];

    #[test]
    fn a_ready_date_parameter_goes_back_to_pending_with_a_backfill_for_its_type() {
        let Some(admin) = test_url("postgres migrations: date spans") else {
            return;
        };
        let url = fresh_database(&admin, "mdatespans");
        let mut client = connect(&url);
        run(&mut client, &MIGRATIONS[..4]).unwrap();
        client.batch_execute(&date_fixtures(None)).unwrap();
        run(&mut client, MIGRATIONS).unwrap();
        let (parameters, jobs) = near_dump(&mut client, false);
        assert_eq!(parameters, DATE_PARAMETERS);
        let wanted: Vec<String> = DATE_JOBS
            .iter()
            .enumerate()
            .map(|(at, line)| format!("job {} {line}", at + 1))
            .collect();
        assert_eq!(jobs, wanted);
    }

    #[test]
    fn the_date_span_migration_works_on_each_tenant_under_row_security() {
        let Some(admin) = test_url("postgres migrations: date spans per tenant") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "mdatespansshared");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..7]).unwrap();
        operator
            .batch_execute("INSERT INTO refhir_tenants (name) VALUES ('a'), ('b')")
            .unwrap();
        for tenant in [1, 2] {
            operator
                .batch_execute(&date_fixtures(Some(tenant)))
                .unwrap();
        }

        run(&mut app, SHARED_MIGRATIONS).unwrap();

        let (parameters, jobs) = near_dump(&mut operator, true);
        let mut wanted: Vec<String> = [1, 2]
            .iter()
            .flat_map(|tenant| {
                DATE_PARAMETERS
                    .iter()
                    .map(move |line| format!("{tenant} {line}"))
            })
            .collect();
        wanted.sort();
        assert_eq!(parameters, wanted);
        let wanted: Vec<String> = [1, 2]
            .iter()
            .flat_map(|tenant| DATE_JOBS.iter().map(move |line| (*tenant, *line)))
            .enumerate()
            .map(|(at, (tenant, line))| format!("{tenant} job {} {line}", at + 1))
            .collect();
        assert_eq!(jobs, wanted);
        let left: String = app
            .query_one(
                "SELECT COALESCE(current_setting('refhir.tenant', true), '')",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(left, "");
    }

    /// Two tenants as version 9 left them, each with a copy of a shared package's rows, and one
    /// with a package of its own. Version 9 has just queued their composite parameter again. The migration keeps what differs from the shared copy, says what
    /// a tenant lacks, and leaves nothing of what is the same.
    #[test]
    fn the_shared_rows_migration_keeps_only_what_a_tenant_has_of_its_own() {
        let Some(admin) = test_url("postgres migrations: shared rows in place") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "msharedrows");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..8]).unwrap();
        // Package 1 is shared: `twice` is defined two times in it. Package 2 is tenant b's own.
        operator
            .batch_execute(
                "SET refhir.shared_writer = 'on'; \
                 INSERT INTO refhir_tenants (name) VALUES ('a'), ('b'); \
                 INSERT INTO packages (instance_id, name, version, fhir_version, digest) VALUES \
                     (0, 'shared', '1', '4.0.1', 'd'), (2, 'own', '1', '4.0.1', NULL); \
                 INSERT INTO tenant_packages (instance_id, package_id, owner) VALUES \
                     (1, 1, 0), (2, 1, 0), (2, 2, 2); \
                 INSERT INTO base_search_parameters \
                     (package_id, ord, url, base, code, param_type, expression, status, json) \
                 VALUES (1, 0, 'u/same', 'Patient', 'same', 'token', 'x', 'pending', '{}'), \
                        (1, 1, 'u/waits', 'Patient', 'waits', 'token', NULL, 'pending', '{}'), \
                        (1, 2, 'u/lost', 'Patient', 'lost', 'token', NULL, 'pending', '{}'), \
                        (1, 3, 'u/twice', 'Patient', 'twice', 'token', NULL, 'pending', '1'), \
                        (1, 4, 'u/twice', 'Patient', 'twice', 'token', NULL, 'pending', '2'), \
                        (1, 5, 'u/pair', 'Observation', 'pair', 'composite', NULL, 'pending', '{}'); \
                 INSERT INTO base_expansions (package_id, url, json) VALUES \
                     (1, 'v/same', '1'), (1, 'v/other', '1'), (1, 'v/lost', '1'); \
                 INSERT INTO search_parameters (instance_id, package_id, url, base, code, \
                     param_type, expression, status, json) \
                 VALUES (1, 1, 'u/same', 'Patient', 'same', 'token', 'x', 'ready', '{}'), \
                        (1, 1, 'u/waits', 'Patient', 'waits', 'token', NULL, 'pending', '{}'), \
                        (1, 1, 'u/twice', 'Patient', 'twice', 'token', NULL, 'ready', '2'), \
                        (1, 1, 'u/pair', 'Observation', 'pair', 'composite', NULL, 'ready', '{}'), \
                        (2, 1, 'u/pair', 'Observation', 'pair', 'composite', NULL, 'ready', '{}'), \
                        (2, 1, 'u/same', 'Patient', 'same', 'token', 'x', 'ready', '{}'), \
                        (2, 1, 'u/waits', 'Patient', 'waits', 'token', NULL, 'ready', '{}'), \
                        (2, 1, 'u/lost', 'Patient', 'lost', 'token', NULL, 'ready', '{}'), \
                        (2, 1, 'u/twice', 'Patient', 'twice', 'token', NULL, 'ready', '1'), \
                        (2, 2, 'u/same', 'Patient', 'own', 'token', NULL, 'ready', '{}'); \
                 INSERT INTO value_set_expansion (instance_id, package_id, url, json) VALUES \
                     (1, 1, 'v/same', '1'), (1, 1, 'v/other', '2'), \
                     (2, 1, 'v/same', '1'), (2, 1, 'v/other', '1'), (2, 1, 'v/lost', '1'), \
                     (2, 2, 'v/same', '1'); \
                 INSERT INTO index_backfills \
                     (instance_id, package_id, watermark_ts, tablet, done) VALUES \
                     (1, 1, 5, 'Patient', 0), (2, 1, 5, 'Patient', 1); \
                 INSERT INTO backfill_parameter (instance_id, backfill_id, url) VALUES \
                     (1, 1, 'u/waits'), (2, 2, 'u/waits'); \
                 RESET refhir.shared_writer",
            )
            .unwrap();
        run(&mut app, &SHARED_MIGRATIONS[..9]).unwrap();
        // What each tenant has: the plain rows before, and what the store reads after.
        let has = |client: &mut Client, from: &dyn Fn(i32) -> (String, String)| -> Vec<String> {
            let mut lines = Vec::new();
            for tenant in [1, 2] {
                let (parameters, expansions) = from(tenant);
                for sql in [
                    format!(
                        "SELECT concat_ws(' ', {tenant}, package_id, url, base, code, param_type, \
                             expression, status, json) FROM {parameters} ORDER BY 1"
                    ),
                    format!(
                        "SELECT concat_ws(' ', {tenant}, package_id, url, json) \
                         FROM {expansions} ORDER BY 1"
                    ),
                ] {
                    let rows = client.query(&sql, &[]).unwrap();
                    lines.extend(rows.iter().map(|row| row.get::<_, String>(0)));
                }
            }
            lines
        };
        let before = has(&mut operator, &|tenant| {
            (
                format!("search_parameters WHERE instance_id = {tenant}"),
                format!("value_set_expansion WHERE instance_id = {tenant}"),
            )
        });
        assert_eq!(before.len(), 16);

        run(&mut app, SHARED_MIGRATIONS).unwrap();

        let after = has(&mut operator, &|tenant| {
            let scope = crate::Scope::Tenant(tenant);
            (
                crate::overlay::parameters(scope, "p"),
                crate::overlay::expansions(scope, "e"),
            )
        });
        assert_eq!(after, before);
        let stored = |client: &mut Client, sql: &str| -> Vec<String> {
            let rows = client.query(sql, &[]).unwrap();
            rows.iter().map(|row| row.get(0)).collect()
        };
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', instance_id, package_id, url, status, removed) \
                 FROM search_parameters ORDER BY 1"
            ),
            [
                "1 1 u/lost ready t",
                "1 1 u/pair pending f",
                "1 1 u/twice ready f",
                "1 1 u/waits pending f",
                "2 1 u/pair pending f",
                "2 1 u/twice ready f",
                "2 2 u/same ready f",
            ]
        );
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', instance_id, package_id, url, removed) \
                 FROM value_set_expansion ORDER BY 1"
            ),
            ["1 1 v/lost t", "1 1 v/other f", "2 2 v/same f"]
        );
        // The jobs that are not finished still list what they index.
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', instance_id, backfill_id, url) \
                 FROM backfill_parameter ORDER BY 1"
            ),
            ["1 1 u/waits", "1 3 u/pair", "2 4 u/pair"]
        );

        // Once its job is done, a tenant has the shared parameter again, and no row for it.
        let mut tx = operator.transaction().unwrap();
        crate::overlay::finish_jobs(&mut tx, 1, &[(3, 1, "Observation")]).unwrap();
        tx.commit().unwrap();
        for tenant in [1, 2] {
            let pair = format!(
                "SELECT status || ' ' || shared FROM {} WHERE url = 'u/pair'",
                crate::overlay::parameters(crate::Scope::Tenant(tenant), "p")
            );
            let wanted = ["ready true", "pending false"][tenant as usize - 1];
            assert_eq!(stored(&mut operator, &pair), [wanted]);
        }
    }

    /// Two tenants of a shared package with a `quantity` parameter: tenant a has indexed it, and
    /// tenant b still waits for it. Tenant a also has a quantity parameter in a package of its own,
    /// and does not have a second shared one. Only what tenant a has indexed is queued again.
    #[test]
    fn the_quantity_migration_queues_again_what_each_tenant_has_indexed() {
        let Some(admin) = test_url("postgres migrations: shared quantity") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "msharedqty");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..10]).unwrap();
        operator
            .batch_execute(
                "SET refhir.shared_writer = 'on'; \
                 INSERT INTO refhir_tenants (name) VALUES ('a'), ('b'); \
                 INSERT INTO packages (instance_id, name, version, fhir_version, digest) VALUES \
                     (0, 'shared', '1', '4.0.1', 'd'), (1, 'own', '1', '4.0.1', NULL); \
                 INSERT INTO tenant_packages (instance_id, package_id, owner, waiting) VALUES \
                     (1, 1, 0, '{}'), (2, 1, 0, '{Observation}'), (1, 2, 1, '{}'); \
                 INSERT INTO base_search_parameters \
                     (package_id, ord, url, base, code, param_type, expression, status, json) \
                 VALUES (1, 0, 'u/vq', 'Observation', 'value-quantity', 'quantity', 'x', 'pending', '{}'), \
                        (1, 1, 'u/gone', 'Observation', 'gone', 'quantity', NULL, 'pending', '{}'), \
                        (1, 2, 'u/code', 'Observation', 'code', 'token', NULL, 'pending', '{}'); \
                 INSERT INTO search_parameters (instance_id, package_id, url, base, code, \
                     param_type, expression, status, json, removed) \
                 VALUES (1, 1, 'u/gone', 'Observation', 'gone', 'quantity', NULL, 'ready', '', true), \
                        (1, 2, 'u/own', 'Observation', 'own', 'quantity', NULL, 'ready', '{}', false); \
                 RESET refhir.shared_writer",
            )
            .unwrap();

        run(&mut app, SHARED_MIGRATIONS).unwrap();

        let stored = |client: &mut Client, sql: &str| -> Vec<String> {
            let rows = client.query(sql, &[]).unwrap();
            rows.iter().map(|row| row.get(0)).collect()
        };
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', instance_id, package_id, url, status, removed) \
                 FROM search_parameters ORDER BY 1"
            ),
            [
                "1 1 u/gone ready t",
                "1 1 u/vq pending f",
                "1 2 u/own pending f"
            ]
        );
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', b.instance_id, b.package_id, b.tablet, b.done, l.url) \
                 FROM index_backfills b JOIN backfill_parameter l \
                     ON l.instance_id = b.instance_id AND l.backfill_id = b.id ORDER BY 1"
            ),
            ["1 1 Observation 0 u/vq", "1 2 Observation 0 u/own"]
        );

        // Once its job is done, tenant a has the shared parameter again, and no row for it.
        let job: i64 = operator
            .query_one(
                "SELECT id FROM index_backfills WHERE instance_id = 1 AND package_id = 1",
                &[],
            )
            .unwrap()
            .get(0);
        let mut tx = operator.transaction().unwrap();
        crate::overlay::finish_jobs(&mut tx, 1, &[(job, 1, "Observation")]).unwrap();
        tx.commit().unwrap();
        for tenant in [1, 2] {
            let quantity = format!(
                "SELECT status || ' ' || shared FROM {} WHERE url = 'u/vq'",
                crate::overlay::parameters(crate::Scope::Tenant(tenant), "p")
            );
            let wanted = ["ready true", "pending true"][tenant as usize - 1];
            assert_eq!(stored(&mut operator, &quantity), [wanted]);
        }
    }

    /// Two tenants of a shared package. Tenant a has a Task and tenant b has none, so only the Task
    /// parameters of tenant a are queued again.
    #[test]
    fn the_token_migration_queues_again_the_types_each_tenant_has_a_resource_of() {
        let Some(admin) = test_url("postgres migrations: shared tokens") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "msharedtoken");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..15]).unwrap();
        operator
            .batch_execute(
                "SET refhir.shared_writer = 'on'; \
                 INSERT INTO refhir_tenants (name) VALUES ('a'), ('b'); \
                 INSERT INTO packages (instance_id, name, version, fhir_version, digest) VALUES \
                     (0, 'shared', '1', '4.0.1', 'd'), (1, 'own', '1', '4.0.1', NULL); \
                 INSERT INTO tenant_packages (instance_id, package_id, owner, waiting) VALUES \
                     (1, 1, 0, '{}'), (2, 1, 0, '{}'), (1, 2, 1, '{}'); \
                 INSERT INTO base_search_parameters \
                     (package_id, ord, url, base, code, param_type, expression, status, json) \
                 VALUES (1, 0, 'u/code', 'Task', 'code', 'token', 'x', 'pending', '{}'), \
                        (1, 1, 'u/owner', 'Task', 'owner', 'reference', 'x', 'pending', '{}'), \
                        (1, 2, 'u/date', 'Task', 'modified', 'date', 'x', 'pending', '{}'), \
                        (1, 3, 'u/active', 'Patient', 'active', 'token', 'x', 'pending', '{}'); \
                 INSERT INTO search_parameters (instance_id, package_id, url, base, code, \
                     param_type, expression, status, json) \
                 VALUES (1, 2, 'u/own', 'Task', 'own', 'token', NULL, 'ready', '{}'), \
                        (1, 2, 'u/own-patient', 'Patient', 'own', 'token', NULL, 'ready', '{}'); \
                 INSERT INTO documents \
                     (instance_id, id, ts, table_id, json_value, deleted, prev_ts) \
                 VALUES (1, 't1', 7, 'Task', '{}', 0, NULL), \
                        (2, 'o1', 7, 'Observation', '{}', 0, NULL); \
                 RESET refhir.shared_writer",
            )
            .unwrap();

        run(&mut app, SHARED_MIGRATIONS).unwrap();

        let stored = |client: &mut Client, sql: &str| -> Vec<String> {
            let rows = client.query(sql, &[]).unwrap();
            rows.iter().map(|row| row.get(0)).collect()
        };
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', instance_id, package_id, url, status) COLLATE \"C\" \
                 FROM search_parameters ORDER BY 1"
            ),
            [
                "1 1 u/code pending",
                "1 1 u/owner pending",
                "1 2 u/own pending",
                "1 2 u/own-patient ready"
            ]
        );
        assert_eq!(
            stored(
                &mut operator,
                "SELECT concat_ws(' ', b.instance_id, b.package_id, b.tablet, b.done, l.url) \
                     COLLATE \"C\" \
                 FROM index_backfills b JOIN backfill_parameter l \
                     ON l.instance_id = b.instance_id AND l.backfill_id = b.id ORDER BY 1"
            ),
            [
                "1 1 Task 0 u/code",
                "1 1 Task 0 u/owner",
                "1 2 Task 0 u/own"
            ]
        );
    }

    /// The composite-pair tests' rows: two composites that are ready for one type, one that is
    /// pending, a parameter of another type, and a document. For the instance `tenant` when there
    /// is one.
    fn composite_fixtures(tenant: Option<i32>) -> String {
        let (column, value) = match tenant {
            Some(id) => ("instance_id, ".to_string(), format!("{id}, ")),
            None => (String::new(), String::new()),
        };
        format!(
            "INSERT INTO search_parameters ({column}package_id, url, base, code, param_type, \
                 expression, status, json) VALUES \
                 ({value}1, 'u/cvq', 'Observation', 'code-value-quantity', 'composite', NULL, 'ready', '{{}}'), \
                 ({value}1, 'u/cvc', 'Observation', 'code-value-concept', 'composite', NULL, 'ready', '{{}}'), \
                 ({value}1, 'u/ctq', 'Questionnaire', 'context-type-quantity', 'composite', NULL, 'pending', '{{}}'), \
                 ({value}1, 'u/date', 'Observation', 'date', 'date', NULL, 'ready', '{{}}'); \
             INSERT INTO documents ({column}id, ts, table_id, json_value, deleted, prev_ts) VALUES \
                 ({value}'\\x6f31', 7, '\\x4f', '{{}}', 0, NULL);"
        )
    }

    const COMPOSITE_PARAMETERS: [&str; 4] = [
        "1 u/ctq pending",
        "1 u/cvc pending",
        "1 u/cvq pending",
        "1 u/date ready",
    ];

    const COMPOSITE_JOBS: [&str; 1] =
        ["package 1 Observation watermark 7 cursor - done 0 epoch - urls u/cvc,u/cvq"];

    #[test]
    fn a_ready_composite_parameter_goes_back_to_pending_with_a_backfill_for_its_type() {
        let Some(admin) = test_url("postgres migrations: composite pairs") else {
            return;
        };
        let url = fresh_database(&admin, "mcomposite");
        let mut client = connect(&url);
        run(&mut client, &MIGRATIONS[..5]).unwrap();
        client.batch_execute(&composite_fixtures(None)).unwrap();
        run(&mut client, MIGRATIONS).unwrap();
        let (parameters, jobs) = near_dump(&mut client, false);
        assert_eq!(parameters, COMPOSITE_PARAMETERS);
        assert_eq!(jobs, [format!("job 1 {}", COMPOSITE_JOBS[0])]);
    }

    #[test]
    fn the_composite_pair_migration_works_on_each_tenant_under_row_security() {
        let Some(admin) = test_url("postgres migrations: composite pairs per tenant") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "mcompositeshared");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..8]).unwrap();
        operator
            .batch_execute("INSERT INTO refhir_tenants (name) VALUES ('a'), ('b')")
            .unwrap();
        for tenant in [1, 2] {
            operator
                .batch_execute(&composite_fixtures(Some(tenant)))
                .unwrap();
        }

        run(&mut app, SHARED_MIGRATIONS).unwrap();

        let (parameters, jobs) = near_dump(&mut operator, true);
        let mut wanted: Vec<String> = [1, 2]
            .iter()
            .flat_map(|tenant| {
                COMPOSITE_PARAMETERS
                    .iter()
                    .map(move |line| format!("{tenant} {line}"))
            })
            .collect();
        wanted.sort();
        assert_eq!(parameters, wanted);
        let wanted: Vec<String> = [1, 2]
            .iter()
            .enumerate()
            .map(|(at, tenant)| format!("{tenant} job {} {}", at + 1, COMPOSITE_JOBS[0]))
            .collect();
        assert_eq!(jobs, wanted);
        let left: String = app
            .query_one(
                "SELECT COALESCE(current_setting('refhir.tenant', true), '')",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(left, "");
    }

    /// The four of the shared layout, then a migration that records which tenant the connection
    /// has selected when it runs. The runner applies every pending migration in one transaction,
    /// so a migration that follows `near_index` runs with whatever it left selected.
    static SHARED_THEN_PROBE: [Migration; 5] = [
        Migration {
            version: 1,
            name: "baseline",
            sql: include_str!("../migrations-shared/0001_baseline.sql"),
        },
        Migration {
            version: 2,
            name: "governance",
            sql: include_str!("../migrations-shared/0002_governance.sql"),
        },
        Migration {
            version: 3,
            name: "row_security",
            sql: include_str!("../migrations-shared/0003_row_security.sql"),
        },
        Migration {
            version: 4,
            name: "near_index",
            sql: include_str!("../migrations-shared/0004_near_index.sql"),
        },
        Migration {
            version: 5,
            name: "probe",
            sql: "CREATE TABLE tenant_probe AS \
                  SELECT COALESCE(current_setting('refhir.tenant', true), 'unset') AS selected",
        },
    ];

    /// The shared layout hides every tenant's rows from a connection that has not said which
    /// tenant it serves, and the owner of the tables is bound by that, so a migration that did not
    /// take the tenants in turn would change nothing and say nothing.
    #[test]
    fn the_near_index_migration_works_on_each_tenant_under_row_security() {
        let Some(admin) = test_url("postgres migrations: near index per tenant") else {
            return;
        };
        crate::test_support::ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "mnearshared");
        let mut operator = connect(&url);
        operator
            .batch_execute(&format!(
                "ALTER DATABASE {} OWNER TO {}",
                crate::test_support::database_name(&url),
                crate::test_support::ORDINARY_ROLE
            ))
            .unwrap();
        // The application's role makes the tables, so it owns them and the policies bind it.
        let mut app = connect(&crate::test_support::as_ordinary_role(&url));
        run(&mut app, &SHARED_MIGRATIONS[..3]).unwrap();
        operator
            .batch_execute("INSERT INTO refhir_tenants (name) VALUES ('a'), ('b'), ('c')")
            .unwrap();
        for tenant in [1, 2] {
            operator
                .batch_execute(&near_fixtures(Some(tenant)))
                .unwrap();
        }
        // The third tenant has nothing a migration would change.
        operator
            .batch_execute(
                "INSERT INTO search_parameters (instance_id, package_id, url, base, code, \
                     param_type, expression, status, json) \
                 VALUES (3, 1, 'u/name', 'Location', 'name', 'string', NULL, 'ready', '{}')",
            )
            .unwrap();
        operator
            .batch_execute(
                "INSERT INTO index_backfills (instance_id, package_id, watermark_ts, tablet, \
                     cursor_id, done, claimed_epoch) VALUES (2, 3, 4, 'Location', 'l2', 0, 7); \
                 INSERT INTO backfill_parameter (instance_id, backfill_id, url) \
                     VALUES (2, 1, 'u/near')",
            )
            .unwrap();
        // The connection that migrates serves no tenant, and sees none of this.
        let none: i64 = app
            .query_one("SELECT count(*) FROM search_parameters", &[])
            .unwrap()
            .get(0);
        assert_eq!(none, 0);

        run(&mut app, &SHARED_THEN_PROBE).unwrap();

        let (parameters, jobs) = near_dump(&mut operator, true);
        let mut wanted: Vec<String> = [1, 2]
            .iter()
            .flat_map(|tenant| {
                NEAR_PARAMETERS
                    .iter()
                    .map(move |line| format!("{tenant} {line}"))
            })
            .collect();
        wanted.push("3 1 u/name ready".to_string());
        wanted.sort();
        assert_eq!(parameters, wanted);
        // Tenant 1 had no job, so its jobs are the two new ones; tenant 2 has the one it had, then
        // its two. Each job has its own tenant's watermark: here the same newest document.
        assert_eq!(
            jobs,
            [
                "2 job 1 package 3 Location watermark 4 cursor l2 done 0 epoch 7 urls u/near",
                "1 job 2 package 1 Location watermark 12 cursor - done 0 epoch - urls u/near",
                "1 job 3 package 2 Location watermark 12 cursor - done 0 epoch - urls u/near",
                "2 job 4 package 1 Location watermark 12 cursor - done 0 epoch - urls u/near",
                "2 job 5 package 2 Location watermark 12 cursor - done 0 epoch - urls u/near",
            ]
        );
        // And the migration did not leave a tenant selected: the one that ran after it, in the same
        // transaction, found none, and nor does the connection now.
        let selected: String = operator
            .query_one("SELECT selected FROM tenant_probe", &[])
            .unwrap()
            .get(0);
        assert_eq!(selected, "");
        let left: String = app
            .query_one(
                "SELECT COALESCE(current_setting('refhir.tenant', true), '')",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(left, "");
        assert_eq!(versions(&mut app), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_report_does_not_change_the_database() {
        let Some(admin) = test_url("postgres migrations: report") else {
            return;
        };
        let url = fresh_database(&admin, "mreport");
        let report = migration_report(&url).unwrap();
        assert!(report.can_start());
        assert!(report.render(true).contains("new database"));
        let mut client = connect(&url);
        assert!(!exists(&mut client, "schema_migrations"));
        assert!(!exists(&mut client, "documents"));
    }
}
