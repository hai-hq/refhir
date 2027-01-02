# Schema migrations

ReFHIR keeps its tables in SQLite or Postgres. Their shape is versioned. Every database records
which schema version it has. The binary knows which versions it can run against.

**Before you upgrade ReFHIR, take a backup. Migrations are forward-only and not reversible.** There
is no downgrade. An older ReFHIR cannot use a database that a newer ReFHIR has migrated. The way
back is to restore the backup.

## How it works

- The binary carries an ordered list of migrations. Version numbers are `1, 2, 3, ...`.
- The database has a `schema_migrations` table: `version`, `applied_at` (UTC), and `checksum`
  (SHA-256 of the migration's SQL). A row means that migration is applied.
- At startup, the process compares what the database recorded with what it knows:

  | The database | Startup |
  |---|---|
  | has everything the binary knows | does nothing. It reads `schema_migrations`, takes no lock, and writes nothing. |
  | is behind | applies the pending migrations in order, in **one transaction**. Either all of them apply or none do. |
  | is new | applies every migration |
  | has no `schema_migrations` (a database from a build before 0.0.1) | adopts it as version 1, the baseline |
  | records a version the binary does not know | **refuses to start** (see below) |
  | records a checksum that differs from the binary's | **refuses to start**: the migration was changed after it was applied |

- On Postgres, `refhir migrate --apply` does what startup would do, and exits. When the servers
  connect as a role that may not change the tables ([governance](governance.md)), run it as the
  role that owns them. Such a server then finds the schema current and has nothing to do.
- Two processes starting together cannot both migrate. On Postgres, the migration runs behind a
  transaction-scoped advisory lock. On SQLite, it runs in a `BEGIN IMMEDIATE` transaction. The
  second process waits, and then finds nothing to do.
- On Postgres, a process started with `--role replica` never runs DDL. It waits (up to two
  minutes) for the primary to bring the database to the version that it knows. If the database is
  *ahead* of it, it refuses at once, because waiting would not help. A database that has the whole
  current schema but no `schema_migrations` (its primary still runs the previous release) is
  usable as it is. The replica then starts without waiting. SQLite has no separate schema step for
  replicas. On SQLite, every process that opens the file migrates it, as above. If you want the
  primary to be the one that migrates, start it first.
- On Postgres, a migration waits at most two minutes for a lock. The lock is the advisory lock
  that another migrating process holds, or a table lock held by an open transaction. After that,
  the migration fails startup with an error instead of hanging.

If a migration fails, the transaction rolls back and nothing is recorded. The database is as it
was, and the process exits with the error. Fix the cause and start again.

## A database that is newer than the binary

```
the database is at schema version 3, but this build only knows versions up to 2: it was migrated
by a newer ReFHIR. Refusing to start. ...
```

An older binary cannot know what a newer migration changed, so it does not run. Use the same
ReFHIR version everywhere that shares a database, or restore a backup taken before the upgrade.
The server writes nothing before it refuses.

## Checking before you start: `refhir migrate`

```bash
refhir migrate --status [--config path] [--sqlite path | --postgres url]
refhir migrate --dry-run [...]
```

Both read the database that `refhir` would open (same config file, `REFHIR_POSTGRES_URL`, and
flags). They change nothing. A SQLite file that does not exist is reported as new and is not
created. The Postgres URL is not printed.

- `--status`: the version this build knows, the versions the database recorded (name, time,
  checksum prefix), and what startup would do.
- `--dry-run`: the same, plus the SQL that would run.

The exit code is `0` when it could read the database and this build would start (including when
migrations are pending). It is `1` when this build would refuse to start (a newer database, a
changed checksum, a damaged `schema_migrations`). It is `2` when it could not tell (bad arguments,
an unreadable config file or database). A script can therefore tell "refused" from "could not
look". It does not apply anything. The server applies migrations itself when it starts.

## Upgrading

Restore and test first, and then upgrade in place:

1. Back up the database (`pg_dump`, or copy the SQLite file with its `-wal`/`-shm` while ReFHIR
   is stopped). For a database that holds [tenants](clustering.md), do it as a superuser or a role
   with `BYPASSRLS`. Row-level security does not hide rows from such a role.
2. Restore the backup into a scratch database. Run `refhir migrate --dry-run` against it with the
   **new** binary. Start the new binary on it and test.
3. Before the new binary starts, stop every old process that uses the production database. An old
   binary does not look at `schema_migrations`, so it cannot notice a migration happening under
   it. Run the new version on the primary, standbys, and replicas alike. A new replica waits for
   the primary's migration, but an old one does not know that there is anything to wait for.
4. Start the new binary. The first process to start migrates. The rest wait and continue.

To go back, restore the backup taken in step 1.

### The indexing after an upgrade

A migration that changes the keys of an index queues a backfill for each resource type it touches,
and the server runs these as it starts, before it answers requests. It reads each type once, even
when several migrations and packages queued a backfill for it. The keys that are stored already are
compared 64 MB at a time, so the memory it uses does not grow with the number of resources. The
indexes are read again for each 64 MB, which adds little to a type with a hundred thousand resources
and more to one with several hundred thousand. If the server stops half way, the next start continues
from there.

## The migrations so far

| Version | Name | What it does |
|---|---|---|
| 1 | `baseline` | The schema of the last release that created its tables at startup. |
| 2 | `governance` | Adds `usage_daily`, `request_log`, `audit_log` (hash-chained), and `governance_members`. These tables record what each caller used, the recent requests, who touched which resource, and how many servers share the database. Purely additive. |
| 3 | `near_index` | Changes no table. The `near` search parameter now has an index of its own (see [FHIR API](fhir-api.md#search)). A place stored by an earlier release has no key in it. The migration therefore puts `near` back to pending and queues a backfill for the type that holds it. The server runs the backfill as it starts, before it answers requests (`/readyz` says starting). It takes seconds for tens of thousands of places on SQLite, and minutes on Postgres. Until it is done, a replica answers `near` with `400` (unsupported search parameter). A database with no places has nothing to index. |
| 4 (SQLite), 5 (Postgres) | `date_spans` | Changes no table. A date index now holds a span key for each resource whose dates are two or more days apart. A search with a lower and an upper bound reads these keys (see [FHIR API](fhir-api.md#searching-by-a-date-or-a-time)). The migration puts each `date` search parameter back to pending and queues a backfill for each type that has one. The server runs the backfills as it starts, before it answers requests. A resource that needs no span key is not written again. |
| 5 (SQLite), 6 (Postgres) | `composite_pairs` | Changes no table. A composite index now holds a pair key for each code and value. This applies when the first component is a token and the second is a number, a quantity, or a date. A composite search reads these keys (see [FHIR API](fhir-api.md#search)). The migration puts each `composite` search parameter back to pending and queues a backfill for each type that has one. The server runs the backfills as it starts, before it answers requests. A resource whose keys are already complete is not written again. |
| 6 (SQLite), 7 (Postgres) | `quantity_canonical` | Changes no table. Some values have a code that is a known UCUM unit. A quantity index now holds each such value in the canonical unit of its dimension, in place of its own unit. A search in a UCUM unit then reads the values stored in other units of that dimension (see [FHIR API](fhir-api.md#searching-by-a-quantity)). The migration puts each `quantity` search parameter back to pending and queues a backfill for each type that has one. The server runs the backfills as it starts, before it answers requests. The backfill removes the old key of each resource and writes the new one. |
| 7 (SQLite), 8 (Postgres) | `feed_checkpoints` | Adds the `feed_checkpoints` table. It holds where each follower of the change log got to. R4 Subscription delivery stores its checkpoint there, so a restart or a failover sends the notifications that the old process did not send. Purely additive. |
| 8 (SQLite), 9 (Postgres) | `binary_objects` | Adds the `binary_objects` table. It holds the size of each `Binary` object in the [object store](configuration.md#object-storage-objects). It is empty without an object store. With one, the server lists the objects that are there already once after it starts, and records their sizes. Purely additive. |
| 9 (SQLite), 10 (Postgres) | `history_by_table` | Adds the index `documents_by_table_and_ts`. A page of a type's history then reads only that page. The migration builds the index in its transaction. On Postgres, writes to `documents` wait until the index is built. The build time grows with the number of versions that the database holds. |
| 10 (SQLite only) | `indexes_clustered` | Stores the search index in the order of its primary key (`WITHOUT ROWID`). A range read then gets each row from the key that it reads. In a test with 300,000 rows, a read of 40 rows became about six times faster. The writes became about 40% faster. The migration copies the whole table in its transaction, at about 100,000 rows a second. It needs free disk for a second copy of the table while it runs. |
| 11 | `token_systems` | Changes no table. A token index now holds each resource by the system of its codes too, and a reference index by the identifier of its reference. A search for a system alone (`identifier=http://example.org/licence\|`) and an `:identifier` search read these keys (see [FHIR API](fhir-api.md#search)). The migration puts each `token` and `reference` search parameter back to pending and queues a backfill, for each type that has a resource. The server runs the backfills as it starts, before it answers requests. The backfill adds the new keys, leaves the ones that are still right, and removes a key that this release no longer makes for the resource. |
| 12 | `quantity_systems` | Changes no table. A quantity index now holds a value under a UCUM key only when the value is in the UCUM system. The key is in the canonical unit of the value's dimension, or in its own unit when it has none. A value with no system, or another system, is held under its own code. A search in the UCUM system then counts its matches from the index and reads only the documents of the page (see [FHIR API](fhir-api.md#searching-by-a-quantity)). The migration puts each `quantity` search parameter back to pending and queues a backfill, for each type that has a resource. The server runs the backfills as it starts, before it answers requests. The backfill writes the new key and removes the old one. |
| 13 | `composite_units` | Changes no table. A composite index of a token and a quantity now holds each value by its system and code too, when it has both. It holds a range of quantities by where the range starts and by where it ends. A composite search that compares one end of the quantity then counts its matches from the index and reads only the documents of the page (see [FHIR API](fhir-api.md#search)). The migration puts each `composite` search parameter back to pending and queues a backfill, for each type that has a resource. The server runs the backfills as it starts, before it answers requests. The backfill writes the new keys and removes the old ones. |

A replica on a database that a previous release's primary still owns waits for the primary to
apply the migrations that this build knows. It waits as it would for any later migration. It never
runs DDL itself.
A database that holds [tenants](clustering.md) in one shared layout is numbered on its own. Row-level
security is its version 3. Its version 4 is `near_index`, which does for each tenant what
version 3 does above. Its version 8 is `date_spans`, and its version 9 is `composite_pairs`. Each
does the same for each tenant.
Its version 10 is `shared_rows_in_place`. A tenant no longer holds a copy of the search parameters and
value set expansions of the packages that tenants share. It holds only the rows that differ. The
migration compares what each tenant holds with the shared copy, and keeps the differences. It gives
the space back to the disk at once (13 MB for each tenant with the packages of R4). It changes no
answer and queues no backfill. It takes about 0.6 seconds for each tenant, in one transaction as the
server starts. Allow about ten minutes for a thousand tenants. It holds a lock on those tables while
it runs. It needs room in the database's temporary space for the rows that it keeps.
Its version 11 is `quantity_canonical`, which does for each tenant what version 6 (SQLite) does
above. A shared `quantity` parameter that a tenant has indexed gets a pending row of the tenant's
own until its backfill is done.
Its version 12 is `feed_checkpoints`, which adds the table with `instance_id` and row-level security.
Its version 13 is `binary_objects`, which adds that table in the same way.
Its version 14 is `history_by_table`, which adds the same index with `instance_id` first.
Its version 15 is `audit_id_keys`, which gives each tenant a random key. The server shows a tenant
the ids of its audit and request log rows under that key. So the ids do not show how many rows
other tenants wrote. Ids that a tenant got before the upgrade no longer work as `before` cursors.
Its version 16 is `token_systems`, which does for each tenant what version 11 does above, for
the types that the tenant has a resource of. A shared parameter gets a pending row of the tenant's own
until its backfill is done, as in version 11.
Its version 17 is `tenant_phase`, which adds an empty column to the table of tenants. It says whether a
tenant is being loaded from an [archive](tenant-archive.md) or removed. It takes no time.
Its version 18 is `quantity_systems`. It queues no backfill.
Its version 19 is `composite_units`, which does for each tenant what versions 12 and 13 do above,
for the types that the tenant has a resource of, as version 16 does.
