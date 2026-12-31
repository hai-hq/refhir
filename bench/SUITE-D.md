# Suite D: what each deployment size needs

Status: plan for review. The harness is built. No sub-suite has run. See
[Run each sub-suite](#run-each-sub-suite) and [Arms that wait for an option](#arms-that-wait-for-an-option).

Suite D answers two questions for the options in the
[design](../docs/design/pluggable-backends.md):

1. What does plain ReFHIR need to serve a small and a medium deployment, and where does it stop?
2. Do the options that ReFHIR v1 adds (text rows, a bundled Tantivy index, the commit stream, the
   change feed endpoint, and S3 storage) do better than plain ReFHIR on the same machines?

**Suite D runs on AWS only.** Do not run it, or any part of it, on a laptop or a development
machine. The CI job `bench-smoke` may run the harness at scale XS to test the harness. Its numbers
are not results.

**The budget is $100**, at AWS on-demand prices, with the 16 vCPU quota that the account has now.
The large tier (one million patients) and the outside services (OpenSearch, NATS, Kafka, and
Valkey) wait for a later suite with a larger budget. See [Later](#later-the-large-tier).

## Rules

Suite D follows the [rules for a published result](README.md#rules-for-a-published-result), and
these rules too:

- **Equal cost.** Each option is compared with plain ReFHIR at the same hourly price. The options
  in v1 run inside the ReFHIR process, so most comparisons use the same machines.
- **Correctness first.** A cell with a wrong answer, a wrong view, or a missed removal fails,
  whatever its speed. Each search answer is checked against the known number of matches in the
  manifest, and against the ids of the database path. A search that the server accepts but answers
  wrongly counts as a failure, not as a pass.
- **Every default search parameter.** Each arm indexes every search parameter of the base
  specification. No arm turns parameters off to save disk or time. The report states the size of
  the index with all of them.
- **Same build.** The arms of one comparison use one ReFHIR commit. An arm turns an option on or
  off by configuration only.
- **Inside the budget.** Each sub-suite has a cost cap. If a sub-suite reaches its cap, stop it,
  publish what it has, and mark the rest as not run.

## Deployment tiers

Each tier is a real-world deployment, with a data set and machines to match it.

| Tier | Who it is | Data set | Expected peak | Machines |
| --- | --- | --- | --: | --- |
| Small | One clinic or a small practice | S | 50 requests/s | ReFHIR on one 4 vCPU machine, SQLite |
| Medium | A health startup that works with about 100 hospitals, or a network of clinics | M1 | 500 requests/s | ReFHIR on 8 vCPU (one or two processes), Postgres on 4 vCPU |
| Large (later) | A region or a country | M, L1, L | 2,000 requests/s | 32 vCPU or more. Not in this suite. |

A startup that works with 100 hospitals usually holds the records of its own users, not of every
patient in those hospitals. The medium tier sizes for 100,000 patients with recent history.

The expected peak starts from the 2,000 requests/s of the large tier in the design, scaled by the
number of patients: 2 requests/s for a clinic and 200 for the medium tier. Each tier then adds room
for bursts, integrations, sync clients, and AI agents through MCP. The small tier uses 25 times its
scaled rate, and the medium tier 2.5 times. Each result states the headroom: the knee divided by the
expected peak.

The write rate grows with the number of patients too. A health system with 10 million patients a
year gets about 2,000 resources/s from its EHR feeds at the peak hour, by a published estimate.
Scaled by patients, that is about 20 resources/s at the medium tier and 200 at the large tier. The
write share of each expected peak covers it.

## Data sets

| Data set | Patients | Resources (about) | Database size (about) | Tenants | Use |
| --- | --: | --: | --: | --- | --- |
| XS | 10 | 15,000 | 170 MB | 1 | Harness test in CI only |
| S | 1,123 | 951,000 | 8.3 GB | 1 | Small tier. In the research bucket now. |
| M1 | 100,000 | 10 million (5 to 20 million) | 90 GB (45 to 175 GB) | 3 large, 5 small | Medium tier |

**M1** uses the same Synthea version and seed as S, with 100,000 patients and
`exporter.years_of_history = 1`. Each patient has one year of records, as a young company has. The
resource count is an estimate. Measure it when M1 is built, and write it to the manifest.

M1 has a mix of tenants: three large tenants of 30,000 patients each, and five small tenants of
2,000 patients each. ReFHIR has one writer for each tenant, so this mix tests writes to several
tenants at the same time.

**Build M1 once.** Generate it on the load machine, load it with `refhir import` (the bulk
loader), and store the SQLite and Postgres databases in the research bucket, as for S. Without the
bulk loader, the load through the API takes about 21 hours at the current rate of 131 resources/s.

## Service targets

| Operation | Target |
| --- | --- |
| Read by id | p99 ≤ 50 ms |
| Search with one or more plain parameters | p99 ≤ 500 ms |
| Search with `_sort`, `_total=accurate`, `_include`, chain, or `_has` | p99 ≤ 2 s |
| Write of 1 to 10 resources | p99 ≤ 200 ms |
| Live query | Sustained, as Suite B defines it, with no wrong views and no missed removals |
| Index lag (Tantivy) | p99 ≤ 2 s at 300 resources/s written |
| Feed lag (change feed endpoint) | p99 ≤ 1 s from commit to consumer |

## Machines and prices

Prices are AWS on-demand prices for Linux in eu-north-1, read from the AWS Price List API on
2026-12-25. Check them again before a run, and write them to `infra/hosts.env`.

| Machine | vCPU | Memory | Disk | Price for each hour | Role in Suite D |
| --- | --: | --: | --- | --: | --- |
| m8id.xlarge | 4 | 16 GiB | 237 GB NVMe | $0.2772 | Small tier server. Medium tier, two processes. |
| m8id.2xlarge | 8 | 32 GiB | 474 GB NVMe | $0.5544 | Medium tier, one process (as in Suite A) |
| i4i.xlarge | 4 | 32 GiB | 937 GB NVMe | $0.3590 | Postgres |
| c7i.xlarge | 4 | 8 GiB | EBS | $0.1911 | Load generator |
| c6i.4xlarge | 16 | 32 GiB | EBS | $0.7280 | Build of M1 only, with nothing else running |

EBS gp3 costs $0.0836 for each GB each month in eu-north-1. A 100 GB root disk costs about
$0.011 each hour.

Each setup fits in the 16 vCPU quota:

| Setup | Machines | vCPU | Price for each hour |
| --- | --- | --: | --: |
| Small, SQLite | m8id.xlarge, c7i.xlarge | 8 | $0.47 |
| Small, Postgres | m8id.xlarge, i4i.xlarge, c7i.xlarge | 12 | $0.83 |
| Medium, one process | m8id.2xlarge, i4i.xlarge, c7i.xlarge | 16 | $1.10 |
| Medium, two processes | 2 × m8id.xlarge, i4i.xlarge, c7i.xlarge | 16 | $1.10 |

The two medium setups cost the same. So they compare one 8 vCPU process with a primary and a
replica of 4 vCPU each, at equal cost.

## Sub-suites

Each sub-suite lists its workload, its arms, its metrics, and its decision rules. A rule says
**default** (ReFHIR turns the option on by default), **turn on** (an operator uses it), or
**build** (the project writes the option).

### D-0: plain ReFHIR at each tier

This sub-suite needs no new code. It finds where plain ReFHIR stops, and it gives the baseline of
every other sub-suite.

- **Workload.** Suite A `search`, `complex`, `mixed`, `saturation`, and `ingest`. Suite B scenarios
  2, 3, 4, and 11. Scenarios 8.2 to 8.4 on the two-process setup.
- **Tenant cell (medium).** Writes at the same total rate into one large tenant, and then spread
  across the three large tenants.
- **Arms.**
  - Small: SQLite, and Postgres.
  - Medium: SQLite on one process, Postgres on one process, and Postgres on two processes.
- **Metrics.** Throughput and p50, p95, p99, and p99.9 for each operation. The knee of
  `saturation`, and the headroom over the tier's expected peak. CPU of each process and of
  Postgres. Postgres reads, writes, and buffer hit ratio from `pg_stat_statements` and
  `pg_stat_database`. Replica lag (`published_lag` and `refreshed_ago` in `/healthz?verbose=1`).
  The share of Postgres CPU that the replica spends in `load_index_writes`.
- **Output.** For each tier, the knee, the headroom, and the resource that is the limit: ReFHIR
  CPU, Postgres CPU, Postgres I/O, or locks.
- **Decision rules.**
  - **Recommended setup.** The docs recommend, for each tier, the cheapest arm that holds every
    target at the expected peak, with each process below 70% CPU. If no arm passes, the report
    states the vCPU that the tier needs, from the knee.
  - **Add a replica.** Recommend a replica when one process passes 70% CPU at the expected peak.
  - **Tenants.** If writes spread across three tenants reach at least 2 times the rate of one
    tenant, the docs recommend tenants for write capacity.
- **Cost cap.** Small about 6 hours, $4. Medium about 12 hours, $14.

### D-1: search

The options: planner fixes, then text and trigram rows in ReFHIR's index, then Tantivy bundled in
the ReFHIR binary.

- **Workload.**
  - Suite A `search` and `complex`.
  - New cases:
    - A search with three broad clauses.
    - `_text` on `CarePlan`, `_content` on `Condition` and `Observation`, and `:contains` on
      `Patient.name`. Synthea writes a narrative only on `Patient` and `CarePlan`, so `_text` uses
      `CarePlan`.
    - `_sort=-date` on a broad `Observation` search.
    - `_total=accurate` on a code with more than 10,000 matches (medium only).
  - Quantity cases on body weight (LOINC 29463-7), each with its count in the manifest:
    - `value-quantity=gt80`, with no unit.
    - `value-quantity=gt80|http://unitsofmeasure.org|kg`.
    - `value-quantity=ap80|http://unitsofmeasure.org|kg`, the approximate prefix.
    - `code-value-quantity=29463-7$gt80|http://unitsofmeasure.org|kg`, a composite.
    - A blood pressure search on `component-code-value-quantity`, which only a composite can
      express.
  - A paging cell: page through a search with more than 10,000 matches while 300 resources/s are
    written. No resource comes twice, none is skipped, and every `next` link still works after 10
    minutes.
  - The same searches while 300 resources/s are written, to measure index lag and the share of
    searches that fall back to the database.
  - A live query on `_text` and on `:contains`, for the text rows arm.
  - A restart cell: restart the ReFHIR process during the load, and measure the time until
    Tantivy serves searches again.
- **Arms.**
  1. Database path.
  2. Database path with text and trigram rows.
  3. Tantivy in the same process. On the two-process setup, each process holds its own copy.
- **Tiers.** Small and medium. For each arm, raise the search rate until p99 passes 500 ms, as
  `saturation` does. That rate is the arm's search knee.
- **Metrics.** Throughput and percentiles for each search kind and path. The search knee of each
  arm. Index lag (p50, p99, and maximum). Fallback rate. Parity failures (must be 0). Results that
  the check against the database copy dropped (must be 0). Write p99 with each arm. Memory and disk
  of the Tantivy index. The growth of the index log from text rows. The time to build the index
  from a snapshot.
- **Decision rule, text rows on by default.** At the medium tier, all are true:
  - `_text`, `_content`, and `:contains` meet their target.
  - Live queries on them pass.
  - The index log grows by 30% or less.
  - Write p99 rises by 10% or less.
- **Decision rule, Tantivy as the default search path.** At both tiers, all are true:
  1. Zero parity failures, and zero results dropped by the check.
  2. The search knee is at least 1.25 times that of the database path. No search kind has a p99
     more than 10% worse at the tier's expected peak.
  3. Index lag p99 is 2 s or less at 300 resources/s, and the fallback rate is below 1%.
  4. Write p99 rises by 5% or less.
  5. The index is at most half the size of the database, and the process keeps 25% of its memory
     free.

  If Tantivy passes at the medium tier only, the default stays the database path, and the docs
  recommend Tantivy for medium deployments.
- **Cost cap.** Small about 4 hours, $3. Medium about 10 hours, $12.

### D-2: the commit stream from the primary

Run D-2 only if the commit stream is built. D-0 gives the numbers that decide the build.

- **Decision rule, build.** In D-0 on the two-process setup at 300 commits/s, one of these is true:
  - The replica's log reads use 7% or more of Postgres CPU. With three replicas, that is 20% or
    more.
  - Freshness p95 from the answer passes 250 ms, and more than half of it is the time between the
    commit and the replica's refresh.
- **Workload.** Suite B scenarios 2, 3, 4, 9, and 11 on the two-process setup. A many-tenant cell:
  the eight tenants of M1, each with 10 commits/s and 50 live queries.
- **Arms.** Postgres `NOTIFY` and log reads (now), and the commit stream.
- **Metrics.** Freshness p50, p95, and p99. Wrong views and missed removals (must be 0). Commit p99
  on the primary. Postgres CPU, and the share of it in `load_index_writes`. CPU that the primary
  spends on the stream.
- **Decision rule, default.** The stream arm removes at least half of the cost that triggered the
  build, with zero wrong views, and the stream uses less than 5% of the primary's CPU.
- **Cost cap.** About 5 hours, $6.

### D-4: events for other systems

The options: R4 Subscriptions as now, durable Subscription delivery, and the change feed endpoint.

- **Workload.** Writes at 100, 300, and 1,000 resources/s, in transactions of 1, 10, and 100. One
  and 4 consumers on the load machine read the feed and check it against the writes. Failure cell:
  restart the ReFHIR primary during the writes.
- **Arms.** R4 rest-hook Subscriptions to the load machine. The change feed endpoint.
- **Setup.** Medium, one process, with the S data set. The size of the data does not change the
  feed much.
- **Metrics.** Lag from commit to consumer (p50, p99, and maximum). Lost changes (must be 0).
  Duplicates, and when they happen. Commit p99 with each arm on and off. CPU of the primary, and the
  share of it that the feed readers use. Time to catch up after the restart.
- **Decision rule, turn on.** At 1,000 resources/s, all are true:
  - Commit p99 rises by 5% or less.
  - Lag p99 is 1 s or less.
  - No change is lost after the restart.
  - Duplicates happen only after the restart.
- **Cost cap.** About 4 hours, $5.

### D-5: object storage

- **Workload.** System `$export`, and group `$export` of 10% of the patients. `Binary` create and
  read at 1 MiB, 5 MiB, and 20 MiB, at 1 and 10 requests/s.
- **Arms.** Local disk and inline `Binary` (now). AWS S3 in eu-north-1, as one S3-compatible
  store.
- **Compatibility cell.** The same export and `Binary` cases against Garage, a self-hosted
  S3-compatible store, on the load machine. This cell checks correctness only, so it needs no
  extra machine. ReFHIR uses one adapter for every S3-compatible store.
- **Setup.** Medium, one process, with M1.
- **Metrics.** Export wall time and throughput. Peak disk use and memory of the server. `Binary`
  p50 and p99 for create and read (through ReFHIR, and through a signed URL). Database size growth.
  S3 request and storage cost.
- **Decision rule, turn on for export.** The export is larger than half of the free local disk, or
  more than one process must serve export files.
- **Decision rule, turn on for `Binary`.** `Binary` content is more than 10% of the database size,
  or the deployment stores files larger than 1 MiB often. The gate: `Binary` read p99 through a
  signed URL is at most the inline p99 plus 20 ms for a 1 MiB file.
- **Cost cap.** About 3 hours, plus S3 storage and requests: $5.

## Total cost

| Item | Cost (about) |
| --- | --: |
| Build of M1 (once, stored in S3) | $10 |
| D-0, small and medium | $18 |
| D-1, small and medium | $15 |
| D-2, if the commit stream is built | $6 |
| D-4 | $5 |
| D-5 | $5 |
| Setup, failed runs, and reruns | $25 |
| **Total** | **$84** |

This leaves about $16 of the $100 budget unused. The costs assume on-demand prices and the 16 vCPU
quota.

## Order of the runs

1. D-0 at the small tier. It needs only the existing harness.
2. Build M1, after `refhir import` is merged.
3. D-0 at the medium tier.
4. D-5. It needs only S3 and the export path.
5. D-1, after text rows and the Tantivy index are built.
6. D-4, after the change feed endpoint is merged.
7. D-2, if D-0 shows that the commit stream is worth building, and after it is built.

Publish the small and the medium tier together, in one report. If the budget runs out, publish the
small tier and the sub-suites that finished at the medium tier.

## Run each sub-suite

Run each command on the load machine, in the folder that `setup.sh` fills. `setup.sh` ends with the
values for `targets.json`, `--reset`, and `--restart`. `reset.sh` writes `"cleartext": true` to
`targets.json`, so the clients use HTTP and WebSocket without TLS on the private network. The
rest-hook receivers listen on the private address of the load machine. Each program writes one
`run.json` for each arm, and writes it again after each cell. If the server stops during a cell, the
program marks that cell, ends the arm's run, and goes on with the next arm. To make the report, give
every result folder to `report`:

```bash
go run ./report --prices infra/prices.tsv --out report-out results/*/
```

The search cases of Suite D are in `manifest-d.json`, beside `manifest.json`. `s3.sh` makes the file
when a data set in the bucket does not have it. The research bucket is in `us-east-1`, and the
machines are in `eu-north-1`. AWS charges for data that moves between regions, so count it in the
cost of each setup.

### Build M1

1. Make the build machine: `SETUP=m1-build bench/infra/aws.sh up`.
2. Build and upload M1: `bench/infra/setup.sh --refhir ./refhir --refhir-commit <commit> --packages
   refhir-packages.bundle --build-dataset M1 --backend postgres`.
3. Remove the machine: `bench/infra/aws.sh down`.

The build writes `tenants.json` and the manifests of each tenant. Until `refhir import` is merged,
the prepared databases load through the API.

### D-0

1. To measure the small tier, use `SETUP=small-sqlite` or `SETUP=small-postgres`, and the data set S.
2. To measure the medium tier, use `SETUP=medium-one` or `SETUP=medium-two`, and the data set M1.
3. Run Suite A at the expected peak of the tier (50 or 500):

   ```bash
   ./rest --targets targets.json --reset ./reset.sh --dataset dataset --tier medium \
       --workloads search,complex,mixed,saturation --rate 500
   ```

4. Run `ingest` as in Suite A, without `--tier`. A Bundle without an answer in `--ingest-timeout`
   (10 minutes) counts as failed, and the run goes on.
5. Run the tenant cell at the medium tier. It writes into empty tenants, so it needs no data in them:

   ```bash
   ./rest --targets targets.json --reset ./reset.sh --dataset dataset --tier medium \
       --tenants t1,t2,t3 --tenant t1 --workloads tenants
   ```

6. Run Suite B: `./sync --targets targets.json --reset ./reset.sh --tier medium --scenarios
   2,3,4,11`. On `medium-two`, add the scenarios `8.2,8.3,8.4`.

### D-1

The Tantivy arm is out of the runs while Tantivy support is experimental. To run it, add `tantivy`
to `--arms`.

Run the arms one after the other on the same setup. `--rate` is the expected peak of the tier:

```bash
./rest --targets targets.json --reset ./reset.sh --dataset dataset --tier medium --rate 500 \
    --arms database,text-rows \
    --workloads search,complex,search-d,search-knee,parity,search-writes,paging,restart
```

- `search-d` sends the new cases. `search-knee` raises their rate until p99 passes 500 ms.
- The `subject`, `subject-include` and `subject-revinclude` cases are Suite A's reference,
  include and revinclude cases with `subject=` in place of `patient=`. `patient` reads the
  resource it names, so only the database answers it. `subject` lets the index answer.
- `parity` writes `parity.json`: the ids of every case with 10,000 matches or fewer. The report
  compares each arm with the database path. Both arms start from one prepared database.
- `search-writes` sends the searches with 300 writes/s (`--write-rate`). It measures the index lag
  and the share of searches that fall back to the database.
- `paging` pages through the largest code while writes go on, and keeps a `next` link for 10
  minutes (`--paging-hold`).
- `restart` stops the server with SIGTERM, then with SIGKILL, during writes. It measures the time
  until the server, and then the index, are ready. It checks that every confirmed write is there.

### D-2

Run on `medium-two`, first with the database arm, then with the commit stream:

```bash
./sync --targets targets.json --reset ./reset.sh --tier medium --server-arm database \
    --tenants t1,t2,t3,s1,s2,s3,s4,s5 --scenarios 2,3,4,9,11,12
./sync --targets targets.json --reset ./reset.sh --tier medium --server-arm commit-stream \
    --tenants t1,t2,t3,s1,s2,s3,s4,s5 --scenarios 2,3,4,9,11,12
```

Scenario 12 runs one cell in each tenant at the same time: 10 commits/s and 50 live queries each.

### D-4

Run on `medium-one` with S. The consumers run on the load machine:

```bash
./feed --targets targets.json --reset ./reset.sh --restart ./restart.sh --tier medium --server-arm none
./feed --targets targets.json --reset ./reset.sh --restart ./restart.sh --tier medium --server-arm feed
./feed --targets targets.json --reset ./reset.sh --restart ./restart.sh --tier medium --server-arm sub-hook
```

`none` measures the commit p99 with no consumer. Each cell checks every change that a consumer
reads against the writes that the server confirmed. The failure cell kills the server with SIGKILL
in the middle of its window.

### D-5

1. Make the objects bucket one time: `bench/infra/bucket.sh objects`. Its objects expire after 7
   days.
2. Run the local and the S3 arms on `medium-one` with M1:

   ```bash
   ./rest --targets targets.json --reset ./reset.sh --dataset dataset --tier medium \
       --arms local,s3 --objects-bucket <bucket> --workloads export,export-group,binary,objects-compat
   ```

3. Start Garage on the load machine: `./garage.sh up`. It writes `garage.env`.
4. Run the compatibility cell: `./rest ... --arms garage --workloads objects-compat,export,binary`.
5. Stop Garage: `./garage.sh down`.

## Arms that wait for an option

An arm turns an option on with the config keys of the
[design](../docs/design/pluggable-backends.md). If the server does not start with the config, says
that it ignores the section, or answers 404 at the option's endpoint, the arm does not run. Its
`run.json` then has `"status": "not run"` and the reason, and the report lists it.

| Option | Config | Arms | Sub-suite |
| --- | --- | --- | --- |
| Text and trigram rows | `[search] text_rows = true` | `text-rows` | D-1 |
| The Tantivy search index | `[search] backend = "tantivy"`, `[search.tantivy]` | `tantivy` | D-1 |
| The commit stream from the primary | `[cluster] commit_bus = "primary"` | `commit-stream` | D-2 |
| The change feed endpoint | `[events] feed_endpoint = true` | `feed` | D-4 |
| S3-compatible object storage | `[objects] backend = "s3"` | `s3`, `garage` | D-5 |
| `refhir import` | none | the M1 build | Build of M1 |

The arms `database`, `none`, `notify`, `sub-hook`, and `local` use the default config, so they run
now.

The harness does not measure these parts of the plan yet:

- A live query on `_text` and on `:contains` (D-1, text rows).
- The share of Postgres CPU in `load_index_writes` (D-0 and D-2), and the CPU that the primary
  spends on the stream (D-2).
- The cost of S3 requests and storage (D-5).

The Tantivy arm reads the state of the index from the `search` part of `/healthz?verbose=1`:
`ready`, `lag_ms`, `index_searches`, `fallbacks`, `check_failures`, `index_bytes`, and
`build_seconds`. Without them, the harness measures the lag itself, and the size from the index
folder.

## Later: the large tier

These parts wait for a larger budget and a quota of 32 vCPU or more. The design states when each
one pays off. Write their decision rules when a deployment needs the large tier.

- **Data sets.** M (100,000 patients at the density of S, about 85 million resources and 740 GB),
  L1 (one million patients with one year of history), and L (one million patients at the density of
  S, about 850 million resources and 7.4 TB).
- **Plain ReFHIR at scale.** Several replicas, Postgres hot standbys, and partitions.
- **Outside services, each compared with the light option on the same machine type:**
  - Search: a Tantivy `search` role on its own machine, then OpenSearch.
  - Live-query fan-out: NATS, against the commit stream.
  - Events: NATS JetStream, then Apache Kafka or Redpanda, against the change feed endpoint.
  - Cache and shared limits (D-3): the in-process version cache, then Valkey.
  - Object storage: a self-hosted S3-compatible store, such as Garage.
- **Operational weight.** For each outside service: processes, idle memory, memory and CPU under
  load, disk, setup steps, and build time.
