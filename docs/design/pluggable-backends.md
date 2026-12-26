# Design: optional, pluggable backends

Status: reviewed on 2026-12-25. The [decisions](#decisions-from-the-review) say what ReFHIR v1
builds. The change feed endpoint and `refhir import` are in progress. Nothing else is built.

This document gives a design for optional backends in ReFHIR. It covers five concerns: search, a
cache, live-query fan-out across processes, events for other systems, and object storage. It also
sizes ReFHIR v1 for small and medium deployments, and it gives the order of the steps to serve
about one million patients later. The benchmark plan that decides each step is in
[`bench/SUITE-D.md`](../../bench/SUITE-D.md).

The goal is a server that is light, simple to run, and fast. The products that this document names
are examples. For each concern, the design asks first whether a backend is needed at all. Then it
picks the lightest tool that meets the target, and it names the load at which a heavier tool pays
off.

## Summary

- Plain ReFHIR stays a single binary with no required outside services. ReFHIR v1 builds only
  options that run inside the ReFHIR process or the database. Tantivy, a search library, is part of
  the default build. Each adapter for an outside service is a Cargo feature that is off by default,
  and v1 builds none of them.
- For each concern, the default answer is plain ReFHIR: SQLite or Postgres, and code in the ReFHIR
  process. Features of SQLite and Postgres count as "no new service".
- The database stays the source of truth. ReFHIR already has an ordered, append-only change log:
  the document log and the index log, with one commit timestamp for each commit. Every backend that
  follows the data reads this log from a checkpoint. ReFHIR does not need a separate outbox table.
- Live queries always read the database. Live queries keep their guarantee because every process
  reruns them at a database snapshot, whatever carries the wake-up signal.
- Scale before you add a backend. First, fix the searches that read too much (PRs #158 and #159),
  and merge the live-query PRs (#161, #162, and #163). Then move to Postgres, and add replicas
  behind a load balancer. Find out why ingest slows down as the data grows. No backend fixes
  ingest.
- The steps for each concern:

  | Concern | ReFHIR v1 (no new service) | Later, for a region or a country |
  | --- | --- | --- |
  | Search | Planner fixes, text and trigram rows in ReFHIR's own index, and Tantivy bundled in the binary. Tantivy becomes the default search path if Suite D shows that it does better. | A Tantivy `search` role on machines of its own, then OpenSearch |
  | Cache | None. An in-process version cache comes first when a deployment needs one. | Valkey |
  | Live-query fan-out | Postgres `NOTIFY`, then a commit stream from the primary if Suite D shows a gain | NATS |
  | Events | Durable Subscription delivery, and a change feed endpoint in ReFHIR | NATS JetStream, then the Kafka protocol (Apache Kafka or Redpanda) |
  | Object storage | Local disk, and any S3-compatible store through the signer that ReFHIR has | None |

- The outside services stay in this design as the path for a region or a country. ReFHIR does not
  build them until a deployment at that scale needs them, and Suite D measures them only then.

- Build the shared change feed first. It needs no new dependency, and the search index and the
  event options all use it.

## How this design picks a tool

For each concern, the design takes these steps:

1. **Is a backend needed?** Plain ReFHIR is the default answer. A Postgres or SQLite feature is not
   a new service: for example, full-text search, trigram and GIN indexes, `LISTEN` and `NOTIFY`,
   logical replication, partitions, and read replicas.
2. **Compare the candidates on one table.** The table has the same columns for each concern:
   - **Weight**: 0 is inside the ReFHIR process or the database. 1 is one more single binary with
     no cluster. 2 is a JVM, a cluster that is required for safe use, or both.
   - **Processes** and **idle memory**: what the backend costs when nothing happens. The values
     are orders of size. Suite D measures them.
   - **JVM**, **cluster required**, and **single binary**.
   - **Setup**: what an operator does before the first request.
   - **License**.
   - **Rust client**: how good the client library is.
   - **Gain**: what the backend can give that the step below cannot.
3. **Recommend the lightest option that meets the target.** Recommend a heavier option only where
   the numbers show that the light one fails. Suite D finds the load at which that happens, and the
   decision rules in Suite D state it.

Licenses and client libraries change. Check them again before you build an adapter.

## What ReFHIR does now

This section names the parts of the code that a backend plugs into.

### Storage and the change log

`refhir-persistence` (`crates/persistence/src/lib.rs`) defines the storage contract:

- `PersistenceReader` reads documents and index ranges at a snapshot timestamp.
  `load_documents(range)` returns every document version that was written in a range of commit
  timestamps. `load_index_writes(range)` returns every index row that was written in that range.
- `Persistence` adds the writer side: `write` stores the documents and index rows of one commit in
  one SQL transaction. `advance_published_ts` records the published watermark.
  `wait_for_publish` wakes a reader when the writer announces a commit.
- `refhir-sqlite` and `refhir-postgres` implement the contract.

Storage is append-only. Each version of a document is a row, a delete is a tombstone row, and each
search parameter value is a row in the index log. A read at timestamp *t* takes the newest row at or
before *t*.

Each tenant has one writer process. The committer picks the next commit timestamp, writes the
commit, and then advances the published watermark. A reader that reads up to the published
watermark sees every commit up to it, with no gaps. This is the property that every backend in this
design depends on.

### Search

`crates/fhir/src/search.rs` parses a search into clauses, picks the narrowest index range
(`choose_index`), and reads it through the `Transaction`. If the range decides every clause, the
search reads only the ids of the page (`page_from_index`). Otherwise it decodes each row and checks
the other clauses in memory (`page_by_checking`). Every read records the index intervals that it
touched in a `ReadSet`.

### Live queries

`crates/server/src/sync.rs` runs `/sync`. A live query registers its `ReadSet` with the
`SubscriptionManager` (`crates/database/src/subscription.rs`). When a commit writes a key inside a
read interval, the manager sends an `Invalidation`, and the sync worker reruns the query at the new
snapshot. A transaction Bundle is one commit, so a client never sees half of it.

On a replica, `Database::refresh` (`crates/database/src/lib.rs`) reads the published watermark,
loads the index writes of each new commit with `load_index_writes`, and calls
`apply_external_commit`. That call invalidates the local live queries in commit order. Postgres
`LISTEN` and `NOTIFY` wake the replica (`crates/postgres/src/announce.rs` and `listen.rs`). A
missed notification only delays the replica, because it also looks on a timer. So live-query
fan-out across processes already works on Postgres.

The open PRs change the live-query engine:

- #161 applies only the changed resources to a sorted live search.
- #162 runs a live query once for every connection on a process that watches it.
- #163 resumes a live connection after a reconnect. A reconnect to another process starts the
  query again (`ResumeFailed`).

### R4 Subscriptions

`crates/server/src/jobs.rs` (`deliver_subscriptions`) and `crates/server/src/jobs/outbox.rs`
match each commit against the active Subscriptions on the primary and send the notifications. Each
Subscription has a lane. The progress of delivery is in memory, so a restart of the primary drops
the notifications that wait in memory.

### Bulk export and `Binary`

`$export` is a durable job in the `jobs` table. It writes NDJSON files to a local directory
(`--export-dir`), and the primary serves them. A `Binary` is stored inline in the document log as
base64, up to about 24 MiB with the default request limit. `crates/fhir/src/s3.rs` has an AWS
Signature V4 signer for `GET`, which ReFHIR uses to download packages. It has no SDK dependency.

### Configuration

`crates/refhir/src/config.rs` reads `refhir.toml` (`FileConfig`), and CLI flags and environment
variables override it. Secrets come from the environment. The workspace has no Cargo features for
storage today: the binary has SQLite and Postgres in every build. The bundled SQLite has FTS5.

### Seams

| Concern | Seam | Default now |
| --- | --- | --- |
| Follow the commits | `PersistenceReader::load_documents` and `load_index_writes` from a checkpoint up to the published watermark | Replicas, Subscription delivery |
| Search | Between the parsed search (clauses and controls) and `choose_index` in `search_counted` | Database index ranges |
| Wake-up across processes | `Persistence::wait_for_publish` and `publishes_notifications` | Postgres `NOTIFY`, or a timer on SQLite |
| Cache | `PersistenceReader::latest_document` and `latest_documents` | No document cache. SMART tokens have an in-memory cache. |
| Rate limits and quotas | `[rate_limit]`, `[quota]`, and tenant limits | Counted in each process |
| Export files | The export job's writer and the file route | Local directory |
| `Binary` content | The `Binary` write and read handlers | Inline in the document |

## First cloud run

Suite A ran on AWS in eu-north-1 on 2026-12-24 with SQLite on the server machine. The server was
an m8id.2xlarge (8 vCPU, 32 GiB, local NVMe), and the load machine was a c6i.2xlarge. Scale S has
1,123 patients and 951,444 resources (about 850 resources for each patient). The SQLite file is
8.3 GB, which is about 8.7 KB for each stored resource with its index rows.

| Workload | Result |
| --- | --- |
| `search` (token, string, date, quantity, composite, reference, `_count=20`) | 200 searches/s offered, about 172/s served. p50 0.7 s to 2.2 s, p99 4.7 s to 9.4 s. The server used 6.9 of 8 cores. |
| `mixed` (`read=60,search=25,write=15`) at 200 requests/s | Read p99 2.3 ms, search p99 398 ms, write p99 10 ms to 17 ms |
| `saturation` | Knee at about 650 requests/s |
| `ingest` | 131 resources/s at S, compared with 1,060 at XS |
| `complex` (chain, `_has`, `_include`, `_sort`, `_total=accurate`) | p50 30 s to 35 s. Most requests did not finish. PR #158 fixes compartment, `_has`, and chain searches. |

The run did not use Postgres, replicas, or scale M. So the numbers show where one SQLite process
stops. They do not show where a cluster stops.

## Principles

1. **The database is the source of truth.** The search index, the cache, the commit stream, and
   the event options hold copies that ReFHIR can rebuild from the database at any time. No
   resource write goes to them first. Object storage is the one exception: it holds `Binary`
   content and export files, and the database refers to each object by its key.
2. **No wrong answers when a backend fails.** If a backend is down, slow, or behind, ReFHIR uses
   the database path or answers `503`. It never returns a result that is not true at some
   committed snapshot.
3. **The default build needs no outside service.** Tantivy is a library, and it is part of the
   default build. Each adapter for an outside service is a Cargo feature that is off by default. A
   binary that does not have the feature refuses a configuration that names the backend, with a
   clear message. It does not fall back in silence.
4. **One security model.** ReFHIR authorizes and parses each request before it picks a path.
   Every backend gets the same filters, and ReFHIR checks every result again against the
   database copy before it returns it.
5. **No latency cost when off.** The default path stays the same code. A backend that is off adds
   at most one branch on a configuration value to a request.
6. **Lightest first, and measure.** Each step up has a decision rule in Suite D. A heavier backend
   is built only when its rule shows that the lighter one fails.

## The change feed: the base for every backend

Each backend that follows the data needs every commit, in order, from a checkpoint. After
deduplication, it applies each commit one time. ReFHIR already stores what this needs.

### Why ReFHIR needs no outbox table

A transactional outbox writes an event row in the same transaction as the data, and a relay
publishes the rows later. ReFHIR's document log and index log already are such rows. They commit in
the same SQL transaction as the data, they carry the commit timestamp, and the published watermark
says which timestamps are complete. One writer for each tenant means that there are no gaps below
the watermark. So the relay reads the log itself. This is sometimes called a log-tailing outbox.

### Interface

A new module, `refhir_database::feed`, reads the log and drives the sinks. It has no new
dependency.

```rust
/// One commit, as the log holds it.
pub struct Change {
    pub ts: Timestamp,
    /// The commit before this one, so that a sink can check for a gap.
    pub prev_ts: Timestamp,
    pub documents: Vec<DocumentLogEntry>,
    pub index_writes: Vec<(IndexId, Vec<u8>)>,
}

/// Something that follows the commits: a search index, an event stream, a cache.
pub trait ChangeSink: Send + Sync {
    fn name(&self) -> &str;
    /// The last commit that the sink holds. A sink that can store it with its data, in the same
    /// write, does so. Others store it in the database (`feed_checkpoints`).
    fn checkpoint(&self) -> Result<Option<Timestamp>, SinkError>;
    /// Applies the commits in order. It must be idempotent: the same commit can come twice
    /// after a restart. Returns the new checkpoint.
    fn apply(&self, batch: &[Change]) -> Result<Timestamp, SinkError>;
    /// Builds the sink again from a snapshot, for a first start or a reindex.
    fn rebuild(&self, snapshot: &dyn SnapshotScan, at: Timestamp) -> Result<(), SinkError>;
}
```

The feed driver runs in the process that holds the sink's lease. The default is the primary,
because the primary has each commit in memory. An operator can move a sink to a standby or a
separate process with the same lease mechanism as the writer lease.

The driver does these steps:

1. It reads the sink's checkpoint.
2. It reads the commits after the checkpoint and up to the published watermark, in batches.
3. It gives each batch to `apply` and records the new checkpoint.
4. On an error, it waits, and then it tries the same batch again. The sink's lag grows, and
   `/healthz?verbose=1` shows it.

The same driver can replace the in-memory progress of R4 Subscription delivery. With a stored
checkpoint, a restart sends the notifications that the old process did not send. This needs no
broker.

### History and rebuild

The log keeps every version, so a sink can start from timestamp zero. For a large database, a
rebuild reads the latest documents at a snapshot *T* (`SnapshotScan`), and then the driver follows
the log from *T*. A reindex builds a new copy next to the old one and switches to it when the new
copy has caught up.

If ReFHIR ever compacts old versions, the feed needs a retention horizon. A sink behind the horizon
then rebuilds from a snapshot. Compaction is not in ReFHIR today.

## Search

### Is a backend needed?

Not yet. The database path reads one index range and checks the other clauses on decoded
documents. This is fast when one clause is selective. It costs more when:

- No clause is selective, and the search must decode many rows to fill a page.
- The search asks for `_total=accurate` over a large match set.
- The search sorts a large match set (`_sort`).
- The search has `_text` or `_content`, or a `:contains` string match.
- The search intersects several broad clauses.

At scale S on SQLite, plain searches with `_count=20` saturated 8 cores at about 172/s, with p50
from 0.7 s to 2.2 s. Nobody has profiled the cause yet. Profile it and fix what reads too much,
as with the date search (#148) and the compartment search (#158). SQLite runs inside the server
process, so the server CPU also includes the database work.

Two steps need no new service:

1. **Planner fixes.** Read fewer rows for each search. This is the first step in every case.
2. **Text and trigram rows in ReFHIR's own index.** For `_text`, `_content`, and `:contains`, the
   indexer writes one index row for each word, or for each three-letter sequence (trigram). It
   writes them in the same commit as the other index rows. This works on SQLite and Postgres alike.
   Because the rows are in the index log, a live query on `_text` or `:contains` has a read set, and
   it stays live. The cost is more index rows for each resource with narrative text.

   The engines' own text indexes (SQLite FTS5, Postgres `tsvector` and `pg_trgm` with GIN) are
   the other option at this weight. They rank text better. But they differ between the two engines,
   and they give no read set, so a live query cannot use them.

### Candidates when a separate index is needed

| Option | Weight | Processes | Idle memory | JVM | Cluster required | Single binary | Setup | License | Rust client | Gain |
| --- | --: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Text and trigram rows in ReFHIR's index | 0 | None | None | No | No | Yes (ReFHIR) | None | ReFHIR's | Native | Text search and `:contains` on both engines, with live queries |
| SQLite FTS5, Postgres `tsvector` and `pg_trgm` | 0 | None | None | No | No | Yes | A migration | Public domain, PostgreSQL | Through SQL | Ranked text search |
| Tantivy in a ReFHIR `search` role | 0 to 1 | One more ReFHIR process, or none | Small, plus the page cache of the index | No | No | Yes (ReFHIR) | Start ReFHIR with `--role search` | MIT | Native Rust library | Fast intersections, accurate totals, sorts, text |
| Meilisearch | 1 | One | Small | No | No | Yes | Install one binary | MIT | Official SDK | Text search with typo tolerance. Exact totals are costly, and deep results stop at `maxTotalHits` (1,000 by default). |
| Typesense | 1 | One | The whole index in memory | No | No | Yes | Install one binary | GPL-3.0 | Newer, less complete | Fast text search when the index fits in memory |
| Quickwit | 1 | One or more | Small | No | No | Yes | Install, and give it object storage | Apache 2.0 | REST only | Search over append-only data, such as logs. Updates and deletes are weak. |
| OpenSearch | 2 | Three nodes for safe use | 1 GB heap or more for each node | Yes | Yes | No | Install, size the heap, form a cluster | Apache 2.0 | Official crate, or plain REST | Sharding, replicas, aggregations, scale past one machine |
| Elasticsearch | 2 | Three nodes for safe use | 1 GB heap or more for each node | Yes | Yes | No | The same as OpenSearch | AGPL-3.0, SSPL, or Elastic License | Official crate with pre-release versions | The same as OpenSearch |

FHIR search needs exact matches, exact totals, any sort, and many updates and deletes. That rules
out Quickwit (built for append-only data), Typesense at this size (300 million resources do not fit
in memory), and Meilisearch for `_total=accurate` and deep paging.

### Recommendation

1. **Planner fixes and text rows first.** These need no new service, and they keep live queries
   live.
2. **Then Tantivy, bundled in ReFHIR.** Tantivy is a Rust search library, not a server, and it
   is part of the default build. Each ReFHIR process can hold a Tantivy index of each tenant and
   follow the change feed. A replica already applies every commit, so it can keep its own copy.
   There is no JVM, no cluster, and no extra process.
   - If Suite D-1 shows that Tantivy does better than the database path at the small and the
     medium tier, Tantivy becomes the default search path.
   - Live queries and searches inside a write stay on the database path in every case.
   - For a larger deployment, a `search` role runs the index in processes of its own. The other
     ReFHIR processes ask it over HTTP.
3. **Then OpenSearch, only when one search process is not enough.** This is for a region or a
   country, not for v1. Step up when the large tier shows one of these:
   - One Tantivy process cannot hold the search target (p99 ≤ 500 ms) at the deployment's search
     rate, and a second copy does not fix it. A second copy adds read capacity, but it does not
     split the index.
   - The index of one tenant does not fit on the local disk of one machine.

   Keep the adapter close to the API that OpenSearch and Elasticsearch share, so that a second
   adapter is small.

### Interface

```rust
/// A search that ReFHIR has authorized, parsed, and planned.
pub struct SearchPlan<'a> {
    pub model: &'a ResourceModel,
    pub clauses: &'a [Clause],
    pub controls: &'a Controls,
    /// Filters that come from the caller and never from the query: tenant, compartments,
    /// the search limits of granular scopes, security labels.
    pub access: &'a AccessFilter,
}

/// The ids of one page, and the snapshot that the index matched them at.
pub struct IdPage {
    pub ids: Vec<(DocumentId, Timestamp)>,
    pub total: Option<usize>,
    pub at: Timestamp,
    pub next: Option<String>,
}

pub trait SearchIndex: Send + Sync {
    /// The last commit that the index holds and makes visible to searches.
    fn watermark(&self) -> Option<Timestamp>;
    /// Whether this index can answer every clause and control of the plan.
    fn can_answer(&self, plan: &SearchPlan<'_>) -> bool;
    fn search(&self, plan: &SearchPlan<'_>) -> Result<IdPage, SearchIndexError>;
}
```

The Tantivy adapter and the OpenSearch adapter each implement both `SearchIndex` and `ChangeSink`.
A ReFHIR process that is not the `search` role uses a small client that implements `SearchIndex`
over HTTP. With `backend = "database"`, there is no `SearchIndex`, and `search_counted` runs as it
does now.

### How a search picks a path

1. ReFHIR authorizes the request and parses the search, as now. Every refusal happens here, so it
   is the same on both paths. Examples are an unknown parameter, a scope that does not allow the
   type, and a parameter that the de-identified view does not allow.
2. The search goes to the database path if any of these is true:
   - It is a live query, or it runs inside a write: a conditional create, update, or delete, an
     assumption, or a transaction entry. These need a `ReadSet`.
   - The index cannot answer it (`can_answer` is false).
   - The index is behind by more than `max_lag`, or the index is down.
   - The operator did not route this kind of search to the index.
3. Otherwise ReFHIR asks the index for a page of ids at the index watermark *W*.
4. ReFHIR waits for its own database snapshot to reach *W* (`wait_for_ts`, a short timeout), and
   reads the documents of the page at *W* with `latest_documents`.
5. ReFHIR checks each document again with the same in-memory checks as the database path: the
   clauses, the compartment, and the scope. It also checks that the version at *W* is the version
   that the index matched. If a document fails a check, ReFHIR counts it as an index error and
   answers the request from the database path.
6. ReFHIR applies `_elements`, `_summary`, and the de-identified view to the documents, as now.

The response says which snapshot it is (*W*), as reads do now. A request with
`X-Refhir-Min-Ts` above *W* waits for the index for a short time, and then it uses the database
path.

### Consistency

- **Write order.** The indexer applies commits in order. Each indexed document carries its commit
  timestamp as its version, so a retried or late write cannot replace a newer one. Tantivy has one
  writer for each index. OpenSearch uses external versions.
- **Visibility.** The indexer stores the watermark only after the batch is visible to searches: a
  Tantivy commit and reader reload, or an OpenSearch refresh. So every search at *W* sees every
  commit up to *W*.
- **Snapshots.** The index answers at *W*, and ReFHIR reads the documents at *W*. The page is one
  committed snapshot, never a mix.
- **Index lag.** `max_lag` (default 2 s) sets how far behind the index may be. Past it, searches
  use the database path. The database path is slower, but its answers are right.
- **Down.** A failed request to the index sends that search to the database path. A circuit
  breaker stops asking the index for a short time after several failures.
- **Catalog changes.** A new or changed SearchParameter is not in the index until a backfill job
  writes it. Until then, `can_answer` is false for searches that use it.
- **Reindex.** The indexer builds a new index at snapshot *T*, follows the log from *T*, and
  switches to it when the new index has caught up.
- **Parity.** A test runs every Suite A search case on both paths and requires the same ids and
  totals. Suite D runs the same check.

### Security

- The adapter builds each index query only from a `SearchPlan`. Callers never send raw queries.
  `AccessFilter` adds the tenant, the compartments of a patient-scoped token, and the search
  limits of granular scopes as required filters.
- Step 5 above checks each result again against the database copy, with the code that the
  database path uses (`resource_in_compartment` and the scope checks). A bug in the index or in
  the query translation sends the request to the database path. It cannot leak a resource.
- A bug that leaves out a match is not found at request time. The parity test and Suite D find
  it.
- The index holds identified data. Treat it as a store of protected health information: TLS
  between processes, encryption at rest, the same retention as the database, and no public network
  access. The `search` role accepts requests only from ReFHIR processes that present the cluster's
  shared secret.
- The de-identified view is a projection after ReFHIR reads the document. The index returns only
  ids, never documents. The refusal of a search on an element that the view hides happens before
  ReFHIR picks a path.
- **Tenancy.** Tantivy: one index for each tenant, in a directory of its own. OpenSearch: one index
  for each resource type, with a `tenant` field, routing by tenant, and a filtered alias for each
  tenant. When a tenant's rows are purged, its index directory or its documents are deleted too.
- Audit records the request as now. The path (database or index) is a field of the audit event and
  of the request log.

### How an operator turns it on

Tantivy is in the default build, so it needs no build flag.

```toml
[search]
backend = "tantivy"               # default "database" until Suite D-1 decides. Or "opensearch".
route = ["token", "string", "reference", "uri", "sort", "total"]  # date, quantity and text come later
max_lag = "2s"

[search.tantivy]
dir = "/var/lib/refhir/search"
serve = "each"                    # each process holds a copy. Or "role": --role search processes
```

For OpenSearch, build with `--features search-opensearch` and add `[search.opensearch]` with
`url` and `index_prefix`. The user name and password come from `REFHIR_OPENSEARCH_USERNAME` and
`REFHIR_OPENSEARCH_PASSWORD`.

The first start with a backend builds the index from a snapshot. The database path answers every
search until the index has caught up.

## Cache

### Is a backend needed?

Probably not. A read by id is a lookup in the document log. On SQLite it is in the same process.
On Postgres it is one query, and Postgres keeps hot pages in its buffer cache. In the first run, a
read had p99 2.3 ms at 200 requests/s. ReFHIR has no document cache. SMART tokens and the list of
client origins have an in-memory cache.

Rate limits, quotas, and tenant limits count in each process. With *N* processes behind a load
balancer, a tenant can use *N* times its limit. Postgres can fix this with no new service. Each
process takes a share of a tenant's budget from a row in Postgres every second. It gives back
what it did not use, so the share follows the traffic that each process gets.

### What a cache can hold safely

Storage is append-only, so a document version never changes. The pair (document id, commit
timestamp) names immutable content. A cache that holds versions by that key never holds a stale
value, and it needs no invalidation. The lookup "which version is the latest at snapshot *S*"
still goes to the database, because it is cheap and it is what keeps the snapshot right.

Do not cache search results or "the latest version of X" across processes. Those need
invalidation, and an invalidation that is late gives a wrong answer.

### Candidates

| Option | Weight | Processes | Idle memory | JVM | Cluster required | Single binary | Setup | License | Rust client | Gain |
| --- | --: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| In-process version cache | 0 | None | What the operator gives it | No | No | Yes (ReFHIR) | One setting | ReFHIR's | Native | Fewer database reads for hot documents |
| Limits shared through Postgres | 0 | None | None | No | No | Yes | None | PostgreSQL | Through SQL | One limit across processes, to within one second of traffic |
| memcached | 1 | One | A few MB | No | No | Yes | Install one binary | BSD | Basic | A version cache that every process shares |
| Valkey | 1 | One | A few MB | No | No | Yes | Install one binary | BSD | Mature (`redis-rs`, `fred`) | A shared version cache, and exact shared limits |
| Redis | 1 | One | A few MB | No | No | Yes | Install one binary | Source-available, or AGPL-3.0 from Redis 8 | Mature, the same clients | The same as Valkey |
| Dragonfly | 1 | One | Tens of MB | No | No | Yes | Install one binary | Source-available (not open source) | The Redis clients | More threads on one machine than Valkey |

### Recommendation

1. **In-process version cache, and limits shared through Postgres.** No new service. Turn on the
   cache only when Suite D shows a gain at the large tier.
2. **Valkey, only when Suite D shows that a shared cache beats one more replica.** It is one small
   binary with a permissive license and mature Rust clients. Dragonfly is an option when one Valkey
   process is the limit, but its license is not open source.

### Interface

```rust
pub trait VersionCache: Send + Sync {
    fn get(&self, id: &DocumentId, ts: Timestamp) -> Option<Arc<str>>;
    fn put(&self, id: &DocumentId, ts: Timestamp, json: Arc<str>);
}

/// Counters that every process of a deployment shares.
pub trait SharedCounters: Send + Sync {
    /// Takes `n` from the bucket `key`. Returns whether the request may go on.
    fn take(&self, key: &str, n: u32, rate: Rate) -> Result<bool, CounterError>;
}
```

The defaults are a bounded in-process `VersionCache` (off until Suite D shows a gain), the
in-process counters that ReFHIR has now, and a Postgres implementation of `SharedCounters`.

### Consistency

- A version cache cannot be stale, because its keys name immutable content. A deleted tenant's
  keys carry the tenant in the key, and they expire with a time to live.
- If Valkey or Postgres cannot answer, a cache miss reads the database. Shared counters fall back
  to counting in each process, and ReFHIR logs a warning.

### Security

- Keys carry the tenant. Each deployment has its own Valkey credentials and TLS.
- The cache holds full documents, which are protected health information. ReFHIR applies scopes,
  compartments, and the de-identified view after the read, as now. The cache never decides access.

### How an operator turns it on

```toml
[cache]
versions = "256MiB"               # in-process, default off
shared_limits = "database"        # default "process". Or "redis".
```

For Valkey, build with `--features cache-redis` and add `[cache.redis]` with `url`. The password
comes from `REFHIR_REDIS_PASSWORD`.

## Live-query fan-out across processes

### Is a backend needed?

No. Each replica follows the commit log and invalidates its own live queries (see
[Live queries](#live-queries)). So each process serves its own sockets, and more replicas serve
more sockets. The costs that grow with the number of processes are:

- Each replica reads the index writes of each commit from Postgres. With *R* replicas, Postgres
  answers *R* reads for each commit.
- A transaction that runs `NOTIFY` takes a lock that the whole Postgres cluster shares. The
  primary of each tenant announces at most once every 20 ms to limit this. Many busy tenants on
  one cluster still queue on that lock.
- A reconnect to another process starts the query again (#163), because the resume state is in
  the memory of the old process.

Suite B has not yet measured these costs with replicas on AWS.

### Candidates

| Option | Weight | Processes | Idle memory | JVM | Cluster required | Single binary | Setup | License | Rust client | Gain |
| --- | --: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Postgres `NOTIFY` and log reads (now) | 0 | None | None | No | No | Yes | None | PostgreSQL | Through SQL | Works now |
| Commit stream from the primary | 0 | None | None | No | No | Yes (ReFHIR) | None. Replicas use `--primary-url`. | ReFHIR's | Native | No log reads on Postgres, and no `NOTIFY` lock |
| Postgres logical decoding | 0 | None | None | No | No | Yes | A replication slot for each replica | PostgreSQL | Through the replication protocol | No log reads. A slot of a stopped replica keeps WAL on the primary. |
| NATS | 1 | One | Tens of MB | No | No | Yes | Install one binary | Apache 2.0 | Official (`async-nats`) | One connection for each process, for any number of primaries and replicas |
| Valkey pub/sub or streams | 1 | One | A few MB | No | No | Yes | Install one binary | BSD | Mature | The same as NATS. Useful if Valkey is already there for the cache. |

### Recommendation

1. **Keep `NOTIFY` and log reads.** They work now.
2. **Then a commit stream from the primary.** The primary already has the keys of each commit in
   memory. Each replica opens one WebSocket to its primary, on the `--primary-url` that it already
   has, and gets a stream of commit notes. Postgres then answers no log reads for live queries, and
   there is no `NOTIFY` lock. A process that serves every tenant (`--all-tenants`) gets every
   tenant's notes on one connection.
3. **Then NATS, only when the connections between processes become the limit.** Take many
   primaries (one for each tenant) and many replicas that each serve every tenant. The commit
   stream needs one connection for each pair. NATS needs one for each process. Suite D gives the
   number of processes at which this matters.

### Interface

```rust
pub struct CommitNote {
    pub ts: Timestamp,
    pub prev_ts: Timestamp,
    /// The keys that the commit wrote. Empty when the note is only a wake-up.
    pub keys: Vec<(IndexId, Vec<u8>)>,
}

pub trait CommitBus: Send + Sync {
    fn publish(&self, note: &CommitNote);
    /// Waits for the next note, or for `timeout`.
    fn next(&self, timeout: Duration) -> Option<CommitNote>;
}
```

The defaults are the Postgres announcer and listener that exist now, and an in-process bus for
SQLite. The primary stream needs no new dependency: ReFHIR already has WebSocket code for `/sync`.

### How fan-out keeps "never a wrong view"

A wrong view is a result that was not true at any commit. Fan-out keeps the guarantee with these
rules, whatever carries the notes:

1. A note is a hint. A process never builds a result from a note. It reruns the query, or applies
   the changes of #161, from the database at a snapshot.
2. A process applies notes in commit order. It applies a note only if `prev_ts` is the last commit
   that it applied. If there is a gap, a duplicate, or a note out of order, the process ignores the
   note and reads the log from Postgres (`Database::refresh`).
3. A process also reads the log on a timer. So a lost note delays a view. It does not change it.
4. The published watermark in the database decides what is committed. A note for a commit above
   the watermark waits until the watermark reaches it.

These rules make the stream a transport for speed only. Its failures cost freshness and never
correctness.

### Resume on another process

A reconnect that lands on another process does not need a shared session store. Storage is
append-only, so any process can rerun a query at an old snapshot. The design for cross-process
resume:

1. With each result, the server sends a resume token. The token is signed with a key that is stored
   in the database, the same for every process of a tenant. It holds the query, a hash of the
   caller's scopes, and the commit timestamp of the result.
2. On a reconnect, any process checks the token, reruns the query at the old timestamp and at the
   current one, and sends the difference.
3. If the scopes changed, the catalog changed, or the token is too old, the process starts the
   query again, as #163 does now.

This is a follow-up to #163. It needs no backend.

### Security

A process applies the caller's scopes, compartments, and view when it reruns the query, as now.
A note carries index keys only, never documents. The primary stream accepts only ReFHIR processes
that present the cluster's shared secret. A resume token is bound to one tenant and one caller.

### How an operator turns it on

```toml
[cluster]
commit_bus = "primary"            # default "database". Or "nats".
```

For NATS, build with `--features bus-nats` and add `[cluster.nats]` with `url`. The credentials
come from `REFHIR_NATS_CREDS`.

## Events for other systems

### Is a backend needed?

Often not. R4 Subscriptions send rest-hook and websocket notifications from the primary, and the
change feed above can make their delivery durable. What is missing is a stream of every change for
a data platform, a warehouse, or another service. ReFHIR can serve that stream itself from the
log, with no broker.

### Candidates

| Option | Weight | Processes | Idle memory | JVM | Cluster required | Single binary | Setup | License | Rust client | Gain |
| --- | --: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Durable Subscription delivery | 0 | None | None | No | No | Yes (ReFHIR) | None | ReFHIR's | Native | No lost notifications after a restart |
| A change feed endpoint in ReFHIR | 0 | None | None | No | No | Yes (ReFHIR) | None | ReFHIR's | Native | Every change, from any checkpoint, over HTTP. The consumer keeps its checkpoint. |
| Postgres logical decoding | 0 | None | None | No | No | Yes | A slot for each consumer | PostgreSQL | Through the replication protocol | Consumers read the database's changes. It ties them to ReFHIR's tables. |
| NDJSON files in object storage | 0 to 1 | None | None | No | No | Yes | A bucket | None | The signer that ReFHIR has | Batches for a warehouse, every few minutes |
| NATS JetStream | 1 | One (three for failover) | Tens of MB | No | No | Yes | Install one binary | Apache 2.0 | Official (`async-nats`) | Many consumer groups and retention, without load on the ReFHIR primary |
| Redpanda | 1 to 2 | One (three for failover) | Large: it reserves memory and cores | No | For failover | Yes | Install, tune memory and cores | Source-available (BSL) | Kafka clients | The Kafka protocol without a JVM |
| Apache Kafka | 2 | Three for failover | 1 GB heap or more | Yes | For failover | No | Install, size the heap, set up KRaft | Apache 2.0 | `rdkafka` (wraps a C library), or `rskafka` (pure Rust, fewer features) | The largest set of tools that consume a stream (Kafka Connect, stream processors) |

### Recommendation

1. **Durable Subscription delivery, and a change feed endpoint in ReFHIR.** No new service. The
   endpoint streams NDJSON from a checkpoint, as the log holds it. The review approved it for v1.
2. **Then NATS JetStream.** Step up when several consumers each need their own retention and
   replay. Also step up when the readers of the feed put too much load on the ReFHIR primary. Suite
   D gives the number of consumers and the rate at which this happens.
3. **Then the Kafka protocol, only when it is necessary.** Step up when the consumers require
   Kafka, for example an existing Kafka platform or Kafka Connect. Also step up when Suite D shows
   that one JetStream node cannot hold the rate. Test with Apache Kafka (KRaft) and with Redpanda,
   and let the operator choose. Redpanda is lighter to run, and its license is source-available.

### Message format

Each event sink (the endpoint, JetStream, or Kafka) is a `ChangeSink`, and it writes one message
for each changed resource:

- Subject or topic: one for each tenant, or one shared subject with a `tenant` header.
- Key: `{type}/{id}`. Changes to one resource stay in order.
- Value: the resource as stored, or a tombstone for a delete, with the commit timestamp and the
  version.
- Headers: the commit timestamp, the number of resources in the commit, and the position of the
  resource in the commit. A consumer can group the messages of one transaction.

### Consistency

- Every sink delivers at least once. A consumer removes duplicates by (resource, version), or it
  uses the commit timestamp as an idempotency key.
- A broker sink stores its checkpoint after the broker acknowledges a batch. After a crash, it
  sends the batch again. The endpoint keeps no state: the consumer sends the checkpoint that it
  has.
- Order holds for one resource. Order across resources holds through the commit timestamp.
- If the broker is down, the sink stops and its lag grows. Writes to ReFHIR go on. The log keeps
  every commit, so the sink catches up when the broker is back. `/healthz?verbose=1` shows the lag,
  and an operator sets an alert on it.

### Security

- A stream of every change carries protected health information. The endpoint needs a SMART token
  with a system scope for each type that it streams, and it applies the token's scopes. A broker
  sink uses TLS, its own credentials, and a subject or topic for each tenant.
- An operator can choose a de-identified stream: the sink applies the de-identified view before it
  writes.
- The audit trail records each read of the endpoint, and each sink that is turned on.

### How an operator turns it on

```toml
[events]
feed_endpoint = true              # default false
sink = "none"                     # or "nats" or "kafka"
view = "full"                     # or "deidentified"
```

For JetStream, build with `--features events-nats`. For Kafka, build with
`--features events-kafka`. Each has a section with its addresses, and its credentials come from the
environment.

## Object storage for bulk export and `Binary`

### Is a backend needed?

Not for small deployments. `$export` writes NDJSON to a local directory on the primary. A system
export at one million patients is between 0.4 TB of JSON (300 resources for each patient) and
1.2 TB (the density of S). This is more than the local disk of most servers. Large `Binary` content
is base64 in the document log, so it adds to the database size, to backups, and to the replicas'
reads.

### Candidates

ReFHIR does not depend on AWS. It speaks the S3 API, signed with AWS Signature V4, through its own
signer in `s3.rs`. So the store is the operator's choice: any store that accepts that API works.
Examples are AWS S3, Cloudflare R2, Backblaze B2, Wasabi, Garage, SeaweedFS, MinIO, and Ceph.

| Option | Weight | Processes | JVM | Cluster required | Single binary | Setup | License | Gain |
| --- | --: | --- | --- | --- | --- | --- | --- | --- |
| Local disk (now) | 0 | None | No | No | Yes | None | None | Works now |
| A managed S3-compatible store (AWS S3, R2, B2, Wasabi, or another) | 0 to run | None to run | No | No | Not applicable | A bucket and a policy | Not applicable | No disk limit, signed URLs |
| Garage | 1 | One for each node | No | No | Yes | Install one binary | AGPL-3.0 | A light S3-compatible store on premises |
| SeaweedFS | 1 | One or more | No | No | Yes | Install one binary | Apache 2.0 | The same |
| MinIO | 1 | One or more | No | No | Yes | Install one binary | AGPL-3.0 | The same |
| Ceph | 2 | Many | No | Yes | No | A cluster | LGPL | Large on-premises storage |

### Recommendation

Use local disk until an export or the `Binary` content outgrows it. Then use the S3 API with any
S3-compatible store: the bucket of the operator's cloud provider, or the lightest store that the
operator accepts on premises. ReFHIR has one adapter for all of them.
Adding `PUT`, multipart upload, and presigned `GET` URLs to the signer adds no dependency, so this
backend can be in the default build and off by configuration.

### Interface

```rust
pub trait BlobStore: Send + Sync {
    /// Stores the bytes under a key that the content decides. Idempotent.
    fn put(&self, key: &BlobKey, bytes: &mut dyn Read, content_type: &str) -> Result<(), BlobError>;
    fn get(&self, key: &BlobKey) -> Result<Box<dyn Read + Send>, BlobError>;
    /// A URL that gives read access for `ttl`, if the store can make one.
    fn signed_url(&self, key: &BlobKey, ttl: Duration) -> Option<String>;
    fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
}
```

The default is the local directory that ReFHIR uses now.

### What a store must support

A store works with ReFHIR if it accepts these S3 operations with AWS Signature V4:

- `PutObject` and multipart upload, for large export files.
- `GetObject` and `DeleteObject`.
- `ListObjectsV2`, for the sweep that deletes orphans.
- Presigned `GET` URLs (Signature V4 in the query string). This one is optional. Without it,
  `signed_url` returns nothing, and ReFHIR streams the bytes itself.

Most S3-compatible stores need path-style addresses (`https://host/bucket/key`). ReFHIR uses them
when an endpoint is set. Without an endpoint, ReFHIR uses AWS S3 with virtual-hosted addresses.

### Consistency

- **Export.** The job writes each file to the store, and then it marks the job complete. The status
  response lists the files only after that. The bulk data specification allows
  `requiresAccessToken: false` with signed URLs that expire.
- **`Binary`.** ReFHIR stores the bytes first, under the SHA-256 of the content. Then it commits
  the `Binary` resource with a reference to that key. An object with no committed reference is an
  orphan. A sweep deletes orphans that are older than a grace period. A reader never sees a
  reference to an object that does not exist.
- **Clients see no change.** A read of a `Binary` as a FHIR resource (JSON, XML, or `/sync`) gets
  the bytes from the store and puts them in `data`. A read of the file itself can get a redirect
  to a signed URL.
- If the store is down, an export job waits and tries again, as a job does now. A `Binary` write
  fails with `503`, and nothing is committed.

### Security

- ReFHIR checks `securityContext` and scopes before it streams the content or makes a signed URL,
  as it does now for `GET /Binary/[id]`.
- Signed URLs expire in a short time (default 5 minutes for `Binary`, and the export retention for
  export files).
- Keys carry the tenant as a prefix. Each deployment uses its own bucket policy and server-side
  encryption.

### How an operator turns it on

```toml
[objects]
backend = "s3"                    # default "local". Any S3-compatible store.
endpoint = "https://objects.example.net"  # unset means AWS S3
region = "auto"                   # part of the signature. Some stores need a set value.
bucket = "refhir-prod"
prefix = "{tenant}/"
binary_inline_limit = "256KiB"    # larger Binary content goes to the store
```

The access keys come from the environment, as `s3.rs` reads them now:
`REFHIR_S3_ACCESS_KEY_ID`, `REFHIR_S3_SECRET_ACCESS_KEY`, and `REFHIR_S3_SESSION_TOKEN` for
temporary keys. The endpoint and the region can also come from `REFHIR_S3_ENDPOINT` and
`REFHIR_S3_REGION`. Secrets never go in the configuration file.

## Scale before you add a backend

Do these steps in this order. Each step is cheaper and simpler than a backend, and each one keeps
ReFHIR a single binary.

1. **Fix what reads too much.** Merge #158 and #159. Profile `search` at scale S, where 172
   searches/s used 6.9 cores, and fix the hot spots. Find out why ingest falls from 1,060
   resources/s at XS to 131 at S. At 131 resources/s, a first load of 300 million resources takes
   about 26 days. No backend fixes this.
2. **Merge the live-query PRs.** #161, #162, and #163 cut the work for each live query and each
   reconnect.
3. **Move to Postgres on its own machine.** Use local NVMe. Keep `fsync` and `synchronous_commit`
   on. Tune these settings:
   - `shared_buffers` at about 25% of memory, and `effective_cache_size` at about 75%.
   - `random_page_cost = 1.1` and a large `max_wal_size`.
   - Autovacuum settings for append-only tables.
4. **Add server processes.** Add replicas behind a load balancer for reads, searches, and live
   queries, and a standby for failover. ReFHIR has this now.
5. **Add Postgres read replicas.** Point ReFHIR replicas at Postgres hot standbys. This needs a
   change: a hot standby cannot `LISTEN`, so a ReFHIR replica on one uses the commit stream from
   the primary, or a timer. It also needs a setting for a read URL next to the primary URL.
6. **Partition the large tables.** At about 2.6 TB, the document log and the index log need
   Postgres partitions. For many tenants, partition by a hash of the tenant. For one large tenant,
   partition by a hash of the index id or of the document id. This is a migration.
7. **Split the writers.** Each tenant has its own writer. A deployment that can divide its data
   (by organization or by region) can use tenants to get more write capacity. ReFHIR does not
   search across tenants.

Then add backends, in the order of the next section.

## Target architecture for about one million patients

### Tiers

ReFHIR v1 targets the small and the medium tier. The rest of this section is the large tier, for
later.

| Tier | Who it is | Patients | Resources (about) | Expected peak | Setup |
| --- | --- | --: | --: | --: | --- |
| Small | One clinic or a small practice | 1,000 | 1 million | 50 requests/s | One ReFHIR process with SQLite |
| Medium | A health startup that works with about 100 hospitals, or a network of clinics | 100,000, with recent history | 10 million | 500 requests/s | ReFHIR with Postgres, one or two processes |
| Large (later) | A region or a country | 1,000,000 | 300 million | 2,000 requests/s | The architecture below |

A startup that works with 100 hospitals usually holds the records of its own users, not of every
patient in those hospitals. Suite D measures the small and the medium tier on a budget of $100.
The large tier waits for a larger budget.

### Assumptions for the large tier

- **Data.** One million patients. The S data set has about 850 resources for each patient,
  because Synthea writes ten years of dense history. A production record that holds less history
  has fewer. This design sizes for **300 million resources** (300 for each patient). At the S
  ratio of 8.7 KB for each stored resource, that is about **2.6 TB** in the database. With the
  full Synthea density, it is about 850 million resources and 7.4 TB.
- **Request mix at peak.** 2,000 requests/s: 60% reads by id (1,200/s), 25% searches (500/s), and
  15% writes (300 resources/s, in transactions of 1 to 10 resources). This is the Suite A `mixed`
  mix.
- **Live queries.** 20,000 open live queries on 5,000 sockets, at 300 commits/s.
- **Subscriptions.** 100 rest-hook Subscriptions.
- **Export.** One group export of 50,000 patients each night. One system export each month.
- **Tenancy.** A few large tenants and a few small tenants on the same cluster. One tenant can
  still be large, so the design keeps partitions for one tenant.

### Architecture

The expected end state runs only ReFHIR and Postgres, plus object storage for export. Each heavier
box appears only if its Suite D rule says so.

```text
                 load balancer (HTTP and /sync)
                 |            |            |
          primary          replica 1 ... replica N        (ReFHIR, 8 vCPU each)
          (writer, feed     (reads, search, live queries,
           driver, export,   commit stream from the primary)
           Subscriptions,
           change feed)
                 |                 |
           Postgres primary  --->  Postgres hot standbys   (NVMe, partitioned tables)
                 |
      expected:  S3-compatible store (export files, large Binary)
      if needed: ReFHIR search role with Tantivy, then OpenSearch
      if needed: NATS (JetStream for events, or the commit bus), then Kafka for events
      if needed: Valkey (shared version cache)
```

### Order of the steps

| Step | What | Weight | Gate |
| --- | --- | --: | --- |
| 1 | Fixes: #158, #159, a search profile, an ingest fix, and `refhir import` | 0 | Suite A at S on SQLite: search ≥ 500/s on 8 vCPU, ingest at S ≥ 50% of XS |
| 2 | Live-query PRs #161, #162, #163 | 0 | Suite B scenarios 2, 3, 5, 7, and 11: no wrong views |
| 3 | Postgres, tuned, on its own NVMe machine | 0 | Suite D-0 at the medium tier |
| 4 | Replicas behind a load balancer | 0 | Suite D-0: reads and searches scale with replicas |
| 5 | The change feed, durable Subscription delivery, and limits shared through Postgres | 0 | A restart loses no notification |
| 6 | Text and trigram rows in ReFHIR's index | 0 | Suite D-1 |
| 7 | The commit stream from the primary | 0 | Suite D-2 |
| 8 | S3 API for export and large `Binary` | 0 to 1 | Suite D-5 |
| 9 | Postgres hot standbys and partitions | 0 | The large tier: Postgres CPU or I/O is the limit |
| 10 | Tantivy bundled in ReFHIR, then a `search` role | 0, then 1 | Suite D-1, then the large tier |
| 11 | Change feed endpoint, then NATS JetStream | 0, then 1 | An operator needs a stream, and Suite D-4 |
| 12 | OpenSearch, Kafka, NATS for the bus, or Valkey | 1 to 2 | Each one's step-up rule in Suite D |

ReFHIR v1 covers steps 1 to 8, the bundled Tantivy index of step 10, and the change feed endpoint
of step 11. The other steps wait for the large tier.

A rough sizing for the peak mix is one primary and three or four replicas of 8 vCPU. Postgres has
one primary of 16 vCPU with about 4 TB of NVMe, and one hot standby. This estimate divides the peak
by the mixed knee of about 650 requests/s for each 8-vCPU process. It assumes that the cost of a
search stops growing with the data after step 1. Suite D-0 replaces it with measurements.

## Cargo features and dependencies

| Feature | Backend | New dependencies | When |
| --- | --- | --- | --- |
| none | Change feed, change feed endpoint, text rows, Tantivy, commit stream, limits through Postgres, version cache, S3 API | `tantivy` (pure Rust) | v1 |
| `search-opensearch` | OpenSearch | None beyond an HTTP client and JSON, which the workspace has | Later |
| `bus-nats`, `events-nats` | NATS and JetStream | `async-nats` (pure Rust) | Later |
| `events-kafka` | Apache Kafka or Redpanda | A Kafka client. `rdkafka` wraps a C library. | Later |
| `cache-redis` | Valkey | A Redis protocol client | Later |

The options with no feature are still off by default in the configuration.

There is one release image, with the default build. The outside services are never part of an
image: an operator runs them apart from ReFHIR. Only their client code is in ReFHIR, behind the
features above.

A new crate, `refhir-backends`, holds the traits and the default implementations. Each adapter is
a module behind its feature. `refhir` (the binary) reads the configuration and builds the chosen
implementations at start.

## Risks

- **Two search paths can disagree.** The parity test and the check of each result against the
  database copy limit this. The database path stays the reference.
- **More to run.** Each backend adds a service to operate, to secure, and to back up. This is why
  the design prefers options of weight 0, and requires a measured failure before each step up.
- **More code in ReFHIR.** The light options (text rows, the commit stream, the `search` role, the
  change feed endpoint) move work into ReFHIR. ReFHIR then owns that code. Each one must keep the
  default path unchanged.
- **Latency on the hot path.** Routing a search adds a branch and, on the index path, one network
  call before the database read. ReFHIR changes must not add latency to the default path. When
  this is built, Suite A runs again on AWS with the default build to check it.
- **A larger default build.** Tantivy adds to the binary size and the build time of every build.
  Measure both when it is added, and state them in the release notes.
- **Lag that users see.** A search on the index can be up to `max_lag` behind. `X-Refhir-Min-Ts`
  and the fallback keep read-your-writes for clients that send it.

## What ReFHIR v1 builds

The user confirmed these builds in the review. Each one is a separate pull request. None of them
needs an outside service.

| Build | Status | Default | What decides the default |
| --- | --- | --- | --- |
| [Change feed endpoint](#change-feed-endpoint) | In progress | Off | An operator needs a stream (Suite D-4 checks the cost) |
| [Bulk loader](#bulk-loader) | In progress | Not applicable (a command) | None |
| [Quantity, composite, and paging tests](#quantity-composite-and-paging-tests) | In progress | Not applicable (tests) | None |
| [Tantivy search index](#tantivy-search-index) | In progress | Off | Suite D-1 |
| [Text and trigram rows](#text-and-trigram-rows) | In progress | Off | Suite D-1 |
| [Commit stream from the primary](#commit-stream-from-the-primary) | In progress | Off | Suite D-2 |
| [S3-compatible object storage](#s3-compatible-object-storage) | In progress | Off (local disk) | The size of exports and `Binary` content (Suite D-5) |
| [Durable Subscription delivery](#durable-subscription-delivery) | In progress | On, when it passes its tests | None |
| [Search profiling and planner fixes](#search-profiling-and-planner-fixes) | In progress | On (fixes to the default path) | Parity tests, and lower row counts |
| [Ingest fix](#ingest-fix) | In progress | On (fixes to the default path) | Tests, and work that no longer grows with the data |
| [Suite D harness](#suite-d-harness) | In progress | Not applicable (benchmark code) | None |

### Change feed endpoint

An HTTP endpoint that streams every committed change after a checkpoint, in commit order, as NDJSON.
The consumer keeps its checkpoint. A data platform or another service can follow ReFHIR with no
broker. It also adds the log reader that the other builds use. See
[Events for other systems](#events-for-other-systems).

### Bulk loader

`refhir import` loads Synthea Bundles and NDJSON files into an empty tenant. It writes the same rows
as the API, in large batches. It makes the medium data set of Suite D affordable to load, and it
serves real migrations.

### Quantity, composite, and paging tests

Tests with exact expected results for quantity searches (with and without units, and the `ap`
prefix), composite searches such as blood pressure, and paging while writes happen. A search that
ReFHIR accepts but answers wrongly fails the test.

### Tantivy search index

A Tantivy index of each tenant, bundled in the ReFHIR binary. Each process keeps its own copy from
the commits that it applies. Plain searches can use it. Live queries and searches inside a write
always use the database path. Every result is checked again against the database. See
[Search](#search).

### Text and trigram rows

Index rows for each word (`_text` and `_content`) and for each three-character sequence
(`:contains`), written in the same commit as the other index rows. These searches then use an
index range on both engines, and live queries on them stay live.

### Commit stream from the primary

The primary sends a short note for each commit to each replica over one WebSocket. The replica then
reads no index writes from Postgres for live queries, and the `NOTIFY` lock goes away. A missed or
out-of-order note makes the replica read the log, so the stream can delay a view but not change it.
See [Live-query fan-out across processes](#live-query-fan-out-across-processes).

### S3-compatible object storage

Export files and large `Binary` content go to any store that accepts the S3 API: a cloud provider's
bucket or a self-hosted store. ReFHIR uses its own signer, with no AWS SDK. Clients see no change.
See [Object storage](#object-storage-for-bulk-export-and-binary).

### Durable Subscription delivery

Today, R4 Subscription delivery keeps its progress in the memory of the primary, so a restart drops
the notifications that were not sent. With this build, delivery follows the change log from a
checkpoint in the database. After a restart or a failover, the new primary resumes from that
checkpoint. Each notification goes out at least once, in order for each Subscription, and a failing
endpoint does not delay the others.

### Search profiling and planner fixes

Counters in the search path show, for each search, how many index rows it reads and how many
documents it decodes. Row counts do not depend on the hardware, so tests can find the searches that
read far more than they return, with no load test. The planner fixes make those searches read
less. A short profiling run on AWS waits for the user's approval.

### Ingest fix

Ingest fell from 1,060 resources/s at XS to 131 at S, so the cost of each write grows with the
data. Counters in the write path show the work for each write. Tests load the same Bundles into a
small and a larger database and compare the counts. A count that grows with the data is a cause,
and the fix makes it stop growing. A short profiling run on AWS waits for the user's approval.

### Suite D harness

The benchmark code for [Suite D](../../bench/SUITE-D.md): the AWS setups for each tier, the M1 data
set, the new search, paging, tenant, and restart cases, a consumer for the change feed, and a report
with a table of each decision rule. An arm whose option is not built yet is marked as not run.

### Not started yet

Suite D itself has not run. Each AWS run waits for the user's approval, inside the budget of $100.

## Decisions from the review

The user reviewed this design on 2026-12-25.

| Question | Decision |
| --- | --- |
| Data shape for the large tier | 300 resources for each patient. Suite D does not build the large tier now. |
| Request mix | 2,000 requests/s with the `mixed` ratios, for the large tier |
| Medium tier | 100,000 patients with one year of history |
| Expected peaks | 50 requests/s for a clinic and 500 requests/s for the medium tier. These are the large tier's rate scaled by patients, with room for bursts, integrations, and AI agents. |
| Publication | The small and the medium tier together, in one report |
| Tenancy | A few large tenants and a few small tenants |
| Tantivy | Bundled in the default binary. It becomes the default search path if Suite D-1 shows that it does better. OpenSearch only for a region or a country. |
| Text and trigram rows | Yes |
| Change feed endpoint | Yes, in v1. In progress. |
| Commit stream from the primary | Yes, if Suite D-2 shows a gain |
| Benchmark at one million patients | Later, with the large tier |
| Bulk loader (`refhir import`) | Yes, in v1. In progress. |
| Second release image | No. There is one image, with Tantivy. |
| Self-hosted or managed services | Any option that fits the budget. Object storage is any S3-compatible store. Suite D measures it on AWS S3, and checks one self-hosted store for compatibility. |
| Budget for Suite D | $100. Suite D covers the small and the medium tier. The large tier and the outside services wait for a larger budget. |
