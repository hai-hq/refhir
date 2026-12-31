# Bulk import

`refhir import` loads FHIR data into an empty database. It writes the same rows as the FHIR API,
in large commits. Use it for a migration from another system and for large test data sets.

## What it reads

- Transaction Bundles (`.json`), such as the patient files that Synthea writes.
- Batch Bundles (`.json`), such as the hospital and practitioner files that Synthea writes. Each
  entry commits by itself, as `POST /` does it.
- Single resources (`.json`). Each resource keeps its `id`.
- NDJSON files (`.ndjson`), one resource on each line, such as the output of a FHIR bulk data
  export. Each resource keeps its `id`.

A directory is read recursively. The import ignores files with other extensions and names that
start with a dot.

## Load a database

1. Stop every ReFHIR process that writes to the database.
2. Run the import with the database flags that the server uses:

   ```bash
   refhir import --postgres postgres://refhir@db/refhir data/
   ```

3. Start the server.

The import reads the same configuration file, environment variables, and flags as `refhir`. It
uses the same database, the same packages, and the same reference policy (`--references`). The
import installs the packages first, as the server does at its first start. With
`[search] text_rows = true`, the import writes the text rows of each resource, so the server does
not build them when it starts ([Configuration](configuration.md)).

| Flag | Meaning | Default |
|---|---|---|
| `--sqlite path`, `--postgres url` | The database | As for `refhir` |
| `--tenant name` | The tenant of a shared Postgres database | As for `refhir` |
| `--package dir\|name@version` | A package to install in addition to the release packages | None |
| `--references strict\|fhir` | How references are checked | `strict` |
| `--batch n` | The number of resources in one commit | 10000 |
| `--jobs n` | The number of files that are read and parsed at the same time | The number of cores, at most 8 |

The import writes its progress to standard error every 5 seconds. At the end, it writes the total
number of resources and the rate to standard output.

## Rules

- The database must hold no resources. The import refuses a database that holds resources.
- The import holds the writer lease while it runs. A server cannot start as the primary at the
  same time, and the import cannot start while a primary runs.
- Readers and replicas see nothing of the import until it ends. Then they see all of it at the
  same time.
- The import writes no audit, usage, or request log rows. It is not a client request.
- With `[objects] backend = "s3"`, the import sends `Binary` content larger than
  `binary_inline_limit` to the object store before each commit. Give the import the same
  `[objects]` settings and keys as the server. See
  [Object storage](configuration.md#object-storage-objects).

## Validation and ids

The import uses the code of the FHIR API. Each resource is validated, given an id, and indexed as
`POST /` does it. References to `urn:uuid` entries and conditional references, such as
`Practitioner?identifier=...`, resolve as they do in a transaction.

Many Bundles share one commit. All the resources of one commit have the same `meta.versionId`
and the same `meta.lastUpdated`.

A batch Bundle commits through the FHIR API path, one commit for each entry. If an entry does not
succeed, the import stops. A transaction Bundle commits by itself, through the FHIR API path, if
one of its entries is one of these:

- A request that is not `POST`.
- A conditional request: `ifNoneExist`, `ifMatch`, `ifNoneMatch`, `ifModifiedSince`, or a URL with
  a query.
- A `SearchParameter`, `ValueSet`, `CodeSystem`, or `ConceptMap`. These change the catalog that
  later resources use.

## The order of the files

The import loads files in this order:

1. Synthea `hospitalInformation*.json` files.
2. Synthea `practitionerInformation*.json` files.
3. NDJSON files for `Organization`, `Location`, `Practitioner`, `PractitionerRole`, and
   `Patient`, in that order.
4. All other files, sorted by path.

A resource can refer to a resource in an earlier file or earlier in the same file. With
`--references strict`, a reference to a resource that comes later fails. If your data has
references in both directions, for example between `Encounter` and `Condition`, use
`--references fhir`.

## Errors

The import stops at the first resource that the FHIR API would refuse. The message names the
file and the entry or the line:

```text
refhir import: data/patient-17.json: entry 12: Observation.status: ...
refhir import: data/Patient.ndjson:2: not JSON: ...
```

Entry numbers count from 0, as in `Bundle.entry[0]`. Line numbers count from 1.

## If an import stops

An import that stops before its end cannot continue from where it stopped. To load the data:

1. Correct the cause, for example the bad input.
2. Run the same `refhir import` command again.

The new run removes every row that the stopped import wrote, the `<database>-bulk` file on
SQLite, and the `indexes_held` table on Postgres. Then it loads all the files again.
Objects that the stopped import sent to the store stay there. The sweep deletes them after
`sweep_grace`.
While an unfinished import is in the database, the server does not start. It shows this message:
`an import into this database did not finish`.

**Warning:** On SQLite, if the operating system stops during an import, start again with a new
database file. The import does not sync each commit to the disk, so a power loss can damage the
file.

## Speed

- On Postgres, the import writes each commit with `COPY` and does not wait for the log to reach
  the disk at each commit. At the end, it runs `ANALYZE` on the document and index tables.
- On Postgres, a role that row-level security binds cannot use `COPY`. That role writes with
  `INSERT` statements.
- On SQLite, the import turns off `synchronous` and uses a larger page cache. At the end, it
  restores the settings and checkpoints the log.
- On SQLite, the import keeps the search index rows in a file beside the database,
  `<database>-bulk`. At the end, it sorts the rows, writes them to the index in key order, and
  removes the file. The disk needs free space for this file, about the size of the index.
- On Postgres, the import keeps the search index rows in an unlogged table, `indexes_held`, or
  `indexes_held_<tenant>` for a tenant. At the end, it writes the rows to the index in key order
  and drops the table. The database needs free space for this table, about the size of the index.
- The commits run one after another on one thread. Other threads read and parse the files.
