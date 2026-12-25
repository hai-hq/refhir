# Suite D: when an optional backend pays off

Status: plan for review. The harness for this suite is not built.

Suite D answers two questions for each concern in the
[design](../docs/design/pluggable-backends.md):

1. At what scale and at what load does a backend give more than the same money spent on plain
   ReFHIR?
2. Where a light option and a heavy option both qualify, at what load does the light option fail,
   so that the heavy one pays off?

**Suite D runs on AWS only.** Do not run it, or any part of it, on a laptop or a development
machine. The CI job `bench-smoke` may run the harness at scale XS to test the harness. Its numbers
are not results.

## Rules

Suite D follows the [rules for a published result](README.md#rules-for-a-published-result), and
these rules too:

- **Equal cost.** Each backend arm has a database-only arm of the same hourly price. The
  database-only arm spends the price of the backend machine on more ReFHIR replicas, or on a larger
  Postgres machine, whichever does better in Suite D-0. A backend pays off only if it beats that
  arm.
- **Light before heavy.** Where a light option and a heavy option both qualify, both run on the
  same machine type, at the same scales and rates. The heavy option is chosen only if the light one
  fails a target that the heavy one meets. The report states the scale and the rate at which the
  light option failed.
- **Correctness first.** A cell with a wrong answer, a wrong view, or a missed removal fails,
  whatever its speed. Each search answer is checked against the known number of matches in the
  manifest, and against the ids of the database path.
- **Same build.** The arms of one comparison use one ReFHIR commit, built with every feature that
  the comparison needs. An arm turns a backend on or off by configuration only.
- **Self-hosted backends.** Each backend runs on an EC2 machine of its own, with its configuration
  in `bench/infra/`. Managed AWS services are an option for a later run.
- **One node for each backend.** The 16 and 32 vCPU quotas leave room for one node of each
  backend. A three-node cluster for failover waits for a larger quota. The report says so.

## Service targets

The decision rules compare results with these targets. They come from the target architecture in
the design.

| Operation | Target |
| --- | --- |
| Read by id | p99 ≤ 50 ms |
| Search with one or more plain parameters | p99 ≤ 500 ms |
| Search with `_sort`, `_total=accurate`, `_include`, chain, or `_has` | p99 ≤ 2 s |
| Write of 1 to 10 resources | p99 ≤ 200 ms |
| Live query | Sustained, as Suite B defines it, with no wrong views and no missed removals |
| Index lag (search backend) | p99 ≤ 2 s at 300 resources/s written |
| Stream lag (event backend) | p99 ≤ 1 s from commit to consumer |

## Operational weight

Every backend arm also records what the backend costs to run. The report puts these next to the
speed results, so that a light option and a heavy option can be compared on both.

| Measure | How |
| --- | --- |
| Processes | The processes and machines that the backend needs in the arm |
| Idle memory | Resident memory of the backend after start, with its data loaded, before the load |
| Memory under load | The largest resident memory during the cells |
| CPU under load | CPU cores used, from the 5-second samples |
| Disk | The size of the backend's data at each scale |
| Setup | The number of steps in its `infra/` setup script, and the time from a fresh machine to ready |
| Build time | The time to build the backend's copy of the data from a snapshot, for an index |

## Scales

| Scale | Patients | Resources (about) | Database size (about) | Use in Suite D |
| --- | --: | --: | --: | --- |
| XS | 10 | 15,000 | 170 MB | Harness test in CI only |
| S | 1,123 | 951,000 | 8.3 GB | Every sub-suite |
| M | 100,000 | 85,000,000 | 740 GB | Every sub-suite, after a fast load is ready |
| L1 | 1,000,000 | to be measured | to be measured | Search and reads, near one million patients |

The sizes of M come from the ratios of S: about 850 resources and 8.7 KB of stored data for each
resource. Measure them when M is built.

**L1** is a proposal. Scale L in the README has one million patients at the density of S. That is
about 850 million resources and 7.4 TB. It needs days of loading and a larger quota than 32 vCPU.
L1 uses the same Synthea version and seed with `exporter.years_of_history = 1`, so it has one
million patients with a short history each. It tests what grows with the number of patients:
string and token searches on `Patient`, compartments, and the size of the index. Build it only
after M, and measure its size before you choose its machines.

**Load time.** At the current ingest rate of 131 resources/s at S, M takes about 7.5 days to load.
At 1,060 resources/s (the XS rate), it takes about 22 hours. Scale M needs the ingest fix or a
bulk loader first (see the design's questions). Each prepared database goes to the research bucket
once, as for S.

## Machines and prices

Prices are AWS on-demand prices for Linux in eu-north-1, read from the AWS Price List API on
2026-12-25. Check them again before a run, and write them to `infra/hosts.env`.

| Machine | vCPU | Memory | Disk | Price for each hour | Role in Suite D |
| --- | --: | --: | --- | --: | --- |
| m8id.2xlarge | 8 | 32 GiB | 474 GB NVMe | $0.5544 | ReFHIR server (as in Suite A) |
| m7i.xlarge | 4 | 16 GiB | EBS | $0.2142 | ReFHIR replica, Valkey, NATS |
| m7i.2xlarge | 8 | 32 GiB | EBS | $0.4284 | ReFHIR replica (32 vCPU plan) |
| i4i.xlarge | 4 | 32 GiB | 937 GB NVMe | $0.3590 | Postgres at S, any index at S, JetStream, Kafka, Redpanda, Garage |
| i4i.2xlarge | 8 | 64 GiB | 1,875 GB NVMe | $0.7170 | Postgres at M and L1, any index at M and L1 |
| c7i.xlarge | 4 | 8 GiB | EBS | $0.1911 | Load generator (16 vCPU plan) |
| c6i.2xlarge | 8 | 16 GiB | EBS | $0.3640 | Load generator (32 vCPU plan) |
| c6i.4xlarge | 16 | 32 GiB | EBS | $0.7280 | Load generator for Suite B at 30,000 sockets and more |

EBS gp3 costs $0.0836 for each GB each month in eu-north-1. A 100 GB root disk costs about
$0.011 each hour. The 200 GB disk of the load machine costs about $0.023 each hour.

A light option and a heavy option of one concern run on the same machine type. For example, the
Tantivy `search` role and OpenSearch both run on i4i.2xlarge at scale M.

### Two plans

The account quota is 16 vCPU now, and a request for 32 is pending.

**16 vCPU plan.** Four machines of 4 vCPU each. The results compare arms with each other. They are
not comparable with Suite A, which used an 8 vCPU server.

| Role | Database-only arm | Equal-cost arm | Backend arm |
| --- | --- | --- | --- |
| ReFHIR | m7i.xlarge | m7i.xlarge | m7i.xlarge |
| Postgres | i4i.xlarge | i4i.xlarge | i4i.xlarge |
| Fourth machine | none | m7i.xlarge replica | i4i.xlarge (an index or a broker) or m7i.xlarge (Valkey or NATS) |
| Load | c7i.xlarge | c7i.xlarge | c7i.xlarge |
| Price for each hour | $0.76 | $0.98 | $0.98 to $1.12 |

When the backend machine costs more than one replica, the report states the difference in price.

**32 vCPU plan.** Machines of 8 vCPU, as in Suite A.

| Role | Database-only arm | Equal-cost arm | Backend arm |
| --- | --- | --- | --- |
| ReFHIR | m8id.2xlarge | m8id.2xlarge | m8id.2xlarge |
| Postgres | i4i.2xlarge | i4i.2xlarge | i4i.2xlarge |
| Fourth machine | none | m8id.2xlarge replica | i4i.2xlarge (an index or a broker) or m7i.2xlarge (Valkey or NATS) |
| Load | c6i.2xlarge | c6i.2xlarge | c6i.2xlarge |
| Price for each hour | $1.64 | $2.19 | $2.06 to $2.35 |

## Sub-suites

Each sub-suite lists its workload, its arms, its metrics, and its decision rules. A rule says
**build** (the project writes the option), **turn on** (an operator uses it), or **step up** (an
operator moves from a light option to a heavier one).

### D-0: plain ReFHIR as it scales

This sub-suite needs no backend code. It finds where plain ReFHIR stops, and it gives the
baseline and the equal-cost arm of every other sub-suite.

- **Workload.** Suite A `search`, `complex`, `mixed`, `saturation`, and `ingest`. Suite B scenarios
  2, 3, 4, and 11, and scenarios 8.2 to 8.4 on replicas.
- **Arms.** SQLite on one machine. Postgres with 1, 2, and 3 ReFHIR processes (one primary and up
  to two replicas).
- **Scales.** S and M. L1 for `search` and `mixed` only.
- **Metrics.** Throughput and p50, p95, p99, and p99.9 for each operation. The knee of `saturation`.
  CPU of each process and of Postgres. Postgres reads, writes, and buffer hit ratio from
  `pg_stat_statements` and `pg_stat_database`. Replica lag (`published_lag` and `refreshed_ago` in
  `/healthz?verbose=1`). The share of Postgres time that replicas spend in `load_index_writes`.
- **Output.** For each scale, the knee for each number of processes and the search rate at each
  target. Also the resource that is the limit: ReFHIR CPU, Postgres CPU, Postgres I/O, or locks.
- **Decision rule.** Add a replica when the processes pass 70% CPU at the expected peak. Move to a
  larger Postgres machine, then hot standbys, then partitions, when Postgres is the limit. These
  steps come before any backend.
- **Time and cost.** About 12 hours at S and 24 hours at M on the 32 vCPU plan: about $90, plus
  the build of the data set at M.

### D-1: search

The ladder: planner fixes, then text and trigram rows in ReFHIR's index, then Tantivy in a ReFHIR
`search` role, then OpenSearch.

**D-1a: ceiling test.** This step needs no ReFHIR code. Two small programs load the data set into
each index and run the manifest's search cases, translated by hand, and check the number of
matches:

- A Rust program that builds a Tantivy index on the machine.
- A program that loads OpenSearch through its bulk API.

They measure throughput and latency for each vCPU and for each dollar, and the operational weight.
This gives the best case for each index.

- **Scales.** S and M.
- **Machines.** The index on i4i.xlarge (S) or i4i.2xlarge (M), and the load machine.
- **Time and cost.** About 10 hours: about $15.

**D-1b: ReFHIR with each step.** Run each arm only after its code exists.

- **Workload.**
  - Suite A `search` and `complex`.
  - New cases:
    - A search with three broad clauses.
    - `_text` on `Condition` and `Observation`, and `:contains` on `Patient.name`.
    - `_sort=-date` on a broad `Observation` search.
    - `_total=accurate` on a code with more than 10,000 matches.
  - The same searches while 300 resources/s are written, to measure index lag and the share of
    searches that fall back to the database.
  - A live query on `_text` and on `:contains`, for the text rows arm.
  - A failure cell: stop the index for 60 seconds during the load, then start it again.
- **Arms.**
  1. Database only.
  2. Database with text and trigram rows.
  3. Equal cost.
  4. Tantivy `search` role on its own machine.
  5. OpenSearch on the same machine type, one node.
- **Scales.** S, M, and L1. For each index arm, raise the search rate until p99 passes 500 ms, as
  `saturation` does. That rate is the arm's search knee.
- **Metrics.** Throughput and percentiles for each search kind and path. The search knee of each
  arm. Index lag (p50, p99, and maximum). Fallback rate. Parity failures (must be 0). Results that
  the check against the database copy dropped (must be 0). The operational weight of each arm. The
  growth of the index log from text rows.
- **Decision rule, turn on text rows.** At scale M, all are true:
  - `_text`, `_content`, and `:contains` meet their target.
  - Live queries on them pass.
  - The index log grows by 30% or less.
- **Decision rule, build the Tantivy role.** At scale M, both are true:
  1. In D-0, the equal-cost arm cannot hold the search target at 500 searches/s for at least one
     search kind in the target mix. The target is p99 ≤ 500 ms, or p99 ≤ 2 s for `_sort` and
     `_total=accurate`.
  2. In D-1a, Tantivy holds at least 2 times the throughput for each dollar of that arm for the
     same kinds, at p99 ≤ 500 ms.
- **Decision rule, turn on the Tantivy role.** Route a search kind to the index when both are true:
  1. After steps 1 to 4 of the design, its p99 on the database path passes 500 ms at the
     deployment's search rate. One more replica does not bring it under 500 ms.
  2. The Tantivy arm holds these results at that rate:
     - Search p99 ≤ 500 ms.
     - Index lag p99 ≤ 2 s at 300 resources/s.
     - A fallback rate below 1%.
     - Zero parity failures.
- **Decision rule, step up to OpenSearch.** At the deployment's scale, one of these is true:
  - The deployment's search rate is above the search knee of one Tantivy process, and two Tantivy
    processes together do not hold the target.
  - The Tantivy index of one tenant is larger than the local disk of the largest machine that the
    operator accepts.
  - OpenSearch on the same machine type has a search knee at least 1.5 times that of Tantivy.

  The report states the search knee of the Tantivy arm at S, M, and L1. That number is the load at
  which the step up happens.
- **Time and cost.** About 30 hours on the 32 vCPU plan: about $70. Each index at M needs an hour
  or more to build.

### D-2: live-query fan-out across processes

The ladder: Postgres `NOTIFY` and log reads, then the commit stream from the primary, then NATS.

- **Workload.** Suite B scenarios 2, 3, 4, 9, and 11 on replicas (as 8.2 to 8.4), and scenario 7
  (every connection cut every 5 seconds) with the load balancer sending reconnects to another
  process. Two more cells:
  - Many tenants: 100 tenants, each with 10 commits/s and 50 live queries, on one Postgres cluster.
  - Many primaries: tenants split across 4 primary processes, with 3 replicas that each serve
    every tenant.
- **Arms.** Postgres `NOTIFY` (now), the commit stream from the primary, and NATS. For scenario 7,
  resume on the same process only (#163) and cross-process resume (a later change).
- **Machines (32 vCPU plan).** Primaries and replicas on m7i.xlarge, Postgres on i4i.2xlarge, NATS
  on m7i.xlarge, and the load on c7i.xlarge. Scenario 3 above 30,000 sockets needs c6i.4xlarge for
  the load and waits for a larger quota.
- **Scales.** S and M.
- **Metrics.** Freshness p50, p95, and p99, from the send and from the answer. Wrong views and
  missed removals (must be 0). `lost_live_queries`. Commit p99 on the primary. Postgres CPU, and the
  share of it in `load_index_writes`. CPU that the primaries spend on the commit stream. Replica
  lag. Reconnects that resumed and that started again. The operational weight of NATS.
- **Decision rule, build the commit stream.** It is built if one of these costs shows with three
  replicas at 300 commits/s, or in the many-tenant cell. The stream arm must remove at least half
  of the cost, with zero wrong views.
  - The replicas' log reads use 20% or more of Postgres CPU.
  - Freshness p95 from the answer passes 250 ms, and more than half of it is the time between the
    commit and the replica's refresh.
  - In the many-tenant cell, commit p99 on the primaries is 2 times or more what it is with
    announcements turned off.
- **Decision rule, step up to NATS.** In the many-primaries cell, or at a larger count of
  processes, one of these is true:
  - The commit stream uses 10% or more of a primary's CPU.
  - Freshness p95 on the stream arm is 2 times or more that of the NATS arm.

  The report states the number of primary and replica processes at which this happens.
- **Cross-process resume.** Build it if more than 25% of reconnects start again in scenario 7
  behind a load balancer. Also build it if the full starts use more than 10% of the server CPU.
- **Time and cost.** About 20 hours: about $55.

### D-3: cache and shared limits

The ladder: no cache, then an in-process version cache, then Valkey. For limits: each process,
then shared through Postgres, then Valkey.

- **Workload.** A new Suite A workload, `hotread`: reads by id with a Zipf distribution over
  patients (exponent 1.1), and the searches of each patient's record. The `mixed` workload with
  `hotread` in place of `read`. A limits cell: one tenant at 2 times its rate limit, through 1 and
  through 3 processes.
- **Arms.** No cache. In-process version cache. Valkey version cache. Equal cost (no cache, one
  more replica). For limits: each process, Postgres, and Valkey.
- **Machines.** One primary and two replicas (m7i.xlarge), Postgres on i4i.2xlarge, Valkey on
  m7i.xlarge, and the load on c7i.xlarge.
- **Scales.** S and M. At S the data fits in Postgres memory, so expect little gain. M is the scale
  that decides.
- **Metrics.** Read p50 and p99. Hit rate for each cache. Postgres CPU and reads. Memory of each
  process. For limits: the share of requests let through, compared with the limit, and the
  latency that the check adds. The operational weight of Valkey.
- **Decision rule, turn on the in-process cache.** At M, Postgres CPU passes 60% at the read
  target, and the cache cuts read p99 or Postgres CPU by 25% or more.
- **Decision rule, step up to Valkey for the cache.** With three or more processes, both are true:
  - The Valkey hit rate is 20 points or more above the in-process cache.
  - Read p99 is 25% or more below the equal-cost arm.
- **Decision rule, limits through Postgres.** Turn them on when an operator needs one limit across
  processes. The gate:
  - The check adds at most 1 ms to p99.
  - A tenant at its limit gets the same number of `429` answers with 1 and with 3 processes, within
    5%.
- **Decision rule, step up to Valkey for limits.** Limits through Postgres miss the 5% gate, or
  their updates use 5% or more of Postgres CPU.
- **Time and cost.** About 10 hours: about $25.

### D-4: events for other systems

The ladder: durable Subscription delivery and the change feed endpoint, then NATS JetStream, then
the Kafka protocol (Apache Kafka or Redpanda).

- **Workload.** Writes at 100, 300, 1,000, and 2,000 resources/s, in transactions of 1, 10, and
  100. One, 4, and 16 consumers on the load machine read the stream and check it against the
  writes. Failure cells: stop the broker for 60 seconds, and restart the ReFHIR primary.
- **Arms.**
  1. R4 rest-hook Subscriptions to the load machine (now).
  2. The change feed endpoint in ReFHIR.
  3. NATS JetStream, one node.
  4. Apache Kafka with KRaft, one node.
  5. Redpanda, one node.
- **Machines.** ReFHIR on m8id.2xlarge, Postgres on i4i.2xlarge, the broker on i4i.xlarge, and the
  load on c6i.2xlarge.
- **Scales.** S.
- **Metrics.** Lag from commit to consumer (p50, p99, and maximum). Lost changes (must be 0).
  Duplicates, and when they happen. Commit p99 with each arm on and off. CPU of the primary, and the
  share of it that the feed readers use. Time to catch up after an outage. The operational weight of
  each broker.
- **Decision rule, build.** Build the change feed endpoint when an operator needs a stream of every
  change. Performance does not decide it.
- **Decision rule, turn on.** For each arm, at 1,000 resources/s, all are true:
  - Commit p99 rises by 5% or less.
  - Lag p99 is 1 s or less.
  - No change is lost after either failure.
  - Duplicates happen only after a failure.
- **Decision rule, step up to JetStream.** The feed readers use 10% or more of the primary's CPU,
  or the consumers need retention and replay that is apart from ReFHIR. The report states the
  number of consumers and the rate at which the readers pass 10%.
- **Decision rule, step up to the Kafka protocol.** The consumers require Kafka, or one JetStream
  node fails the turn-on rule at the deployment's rate and a Kafka node passes it. The report states
  the highest rate at which JetStream passes. Choose between Apache Kafka and Redpanda by their
  operational weight and their licenses.
- **Time and cost.** About 14 hours: about $35.

### D-5: object storage

- **Workload.** System `$export` and group `$export` of 10% of the patients. `Binary` create and
  read at 1 MiB, 5 MiB, and 20 MiB, at 1, 10, and 50 requests/s.
- **Arms.** Local disk and inline `Binary` (now). AWS S3 in eu-north-1. Garage on i4i.xlarge, as a
  light self-hosted store.
- **Machines.** ReFHIR on m8id.2xlarge, Postgres on i4i.2xlarge, and the load on c6i.2xlarge.
- **Scales.** S and M.
- **Metrics.** Export wall time and throughput. Peak disk use and memory of the server. `Binary`
  p50 and p99 for create and read (through ReFHIR, and through a signed URL). Database size growth.
  S3 request and storage cost. The operational weight of Garage.
- **Decision rule, turn on for export.** The export is larger than half of the free local disk, or
  more than one process must serve export files.
- **Decision rule, turn on for `Binary`.** `Binary` content is more than 10% of the database size,
  or the deployment stores files larger than 1 MiB often. The gate: `Binary` read p99 through a
  signed URL is at most the inline p99 plus 20 ms for a 1 MiB file.
- **Time and cost.** About 8 hours, plus S3 storage and requests: about $20.

## Total cost

| Item | Cost (about) |
| --- | --: |
| D-0 | $90 |
| D-1a and D-1b | $85 |
| D-2 | $55 |
| D-3 | $25 |
| D-4 | $35 |
| D-5 | $20 |
| Build of scale M (once, stored in S3) | $40 to $150, by the ingest rate |
| Setup, reruns, and margin | $70 |
| **Total** | **$420 to $530** |

The costs assume the 32 vCPU plan and on-demand prices. The 16 vCPU plan costs about half as much
for each hour, but cannot run scale M with a backend arm.

## Order of the runs

1. D-0 at S. It needs only the existing harness and a Postgres machine.
2. D-1a at S and M. It decides whether the Tantivy role is built, and how far OpenSearch is ahead.
3. D-5 at S. It needs only S3, Garage, and the export path.
4. D-0 at M, after the fast load is ready.
5. D-2 and D-3, after the live-query PRs are merged.
6. D-1b, D-4, and the backend arms of D-2 and D-3, after each option is built.

## Harness work that Suite D needs

- `infra/aws.sh`: roles `search`, `cache`, and `broker`, with a machine type for each, and
  `infra/` setup scripts for Tantivy's `search` role, OpenSearch, Valkey, NATS, Kafka, Redpanda,
  and Garage.
- `rest`: the new search cases, the `hotread` workload, the limits cell, searches during writes
  with index lag, and the failure cells.
- `sync`: reconnects through a load balancer, and the many-tenant and many-primaries cells.
- The two programs for D-1a (the ceiling test), and a stream consumer for D-4 that reads the
  endpoint, JetStream, and Kafka.
- A monitor that records the operational weight of each backend.
- `report`: the equal-cost comparison, the light and heavy comparison, and a table of each decision
  rule with its result.
- `run.json`: the backend of each arm, its version, its machine, its settings, and its operational
  weight.
