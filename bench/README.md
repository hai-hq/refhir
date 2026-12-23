# bench: the benchmark harness

This folder measures ReFHIR for published results. It has three suites:

| Suite | Question | Program |
| --- | --- | --- |
| A | How fast is ReFHIR on a standard FHIR workload? | [`rest/`](rest) |
| B | How fresh and how correct is a view from a live query, an R4 Subscription, or polling, and what does each cost? | [`sync/`](sync) |
| C | What does an AI agent do when the data changes while it works? | [`agents/`](agents), [`replay/`](replay) |

It compares **patterns** that ReFHIR serves side by side. It does not run another FHIR server.

To compare two builds of ReFHIR during development, use [`docs/perf`](../docs/perf/README.md) instead. It is quicker, and its numbers are not for publication.

## Try it on one machine

You need Go, Java 17 or later, Docker (for the Postgres backends) and a release build of ReFHIR.

```bash
cargo build --release -p refhir
cd bench
data/build.sh XS
go run ./rest --local --dataset data/sets/XS --repeats 1 --window 10s --rate 50
```

The program prints one line for each cell and writes `results/<date>-rest-<commit>/run.json`. To turn a result into tables and charts:

```bash
go run ./report --draft --out report-out results/<folder>
```

`--local` puts the server, the database and the load on one machine, where they take time from each other. The run is marked `"local": true`, and the report refuses it without `--draft`.

## Rules for a published result

The harness checks these rules, and `report` refuses a run that breaks one:

- The server, the database and the load generator each have a machine of their own.
- The database is durable: `fsync`, `synchronous_commit` and `full_page_writes` are on, or SQLite runs with `synchronous=FULL`.
- Each cell ran at least 5 times.
- The offset of every machine's clock is known at the start and at the end.
- The commits of ReFHIR and of the harness are known, and the harness had no uncommitted changes.

Suite C has [rules of its own](#suite-c-agents-that-act-while-the-data-changes).

Load is **open loop**: requests go out at a fixed rate, whether or not the server keeps up, and latency runs from the *planned* send time. A server that falls behind cannot hide it. A success with the wrong content counts as an error: every search of the data set has a known number of matches.

## Data sets

```bash
data/build.sh S
```

| Scale | Patients | Use |
| --- | --: | --- |
| XS | 10 | development, and the CI job |
| S | 1,000 | |
| M | 100,000 | |
| L | 1,000,000 | optional |

The data comes from [Synthea](https://github.com/synthetichealth/synthea) at a fixed version, seed, date and time zone, so the same script gives the same data everywhere. [`data/synthea.properties`](data/synthea.properties) holds the settings. The script writes these files to `data/sets/<scale>/`:

- `manifest.json`: the number of resources of each type, the size, and every benchmark search with its number of matches. The matches are counted in the files, not asked of the server.
- `refhir.sqlite` and `refhir.dump`: a prepared database for each backend, checked against the manifest. A `.packages` file beside each one names the FHIR packages it holds. A run has to use the same packages.
- `load-<backend>.json`: how the load went, with every Bundle the server refused and why. ReFHIR refuses none.

A patient is about 1,400 resources and 2 MB. Plan for the time a load takes: divide the number of resources by the ingest rate that Suite A reports. A large set needs hours or days. `--no-prepare` makes the data without the databases, and `--jobs` sets how many shards are generated at once. To pass options to the server that prepares the databases, put them after `--`, such as `-- --package-bundle refhir-packages.bundle`.

## Set up the machines

[`infra/`](infra) has scripts for AWS. **The machines cost money until you remove them.**

```bash
bench/infra/aws.sh up          # server, database and load machines in one zone
bench/infra/setup.sh --refhir ./refhir --refhir-commit abc1234 \
    --packages refhir-packages.bundle --dataset bench/data/sets/S --backend postgres
```

`refhir` is a Linux build, and `refhir package-bundle --out refhir-packages.bundle` makes the packages file. A release image holds both. Before a published run, write the hourly price of each machine to `infra/hosts.env`, for the cost column. For replicas, use `REPLICAS=2` with `aws.sh up` and `--backend postgres-replicas`.

The default is 8 vCPU and 32 GB with a local NVMe disk for the server and for Postgres 17, and 16 vCPU for the load machine. [`infra/postgres.conf`](infra/postgres.conf) holds the Postgres settings. On another provider, write `hosts.env` yourself: `aws.sh` shows its lines.

`setup.sh` ends with the commands to run on the load machine. `--reset ./reset.sh` lets a suite put the prepared database back and change the server's configuration between cells.

```bash
bench/infra/aws.sh down        # removes every machine that `up` made
```

## Suite A: a standard FHIR workload

| Workload | What it sends |
| --- | --- |
| `search` | Token, string, date, reference, quantity and composite searches, `_count=20` |
| `complex` | Chain, `_has`, `_include`, `_revinclude`, `_include:iterate`, `_sort`, `_total=accurate`, and a patient compartment |
| `everything` | `Patient/$everything`, to its last page |
| `crud` | Create, read, vread, update, patch and delete on nine types |
| `transactions` | Transaction Bundles of 1, 10 and 100 entries |
| `mixed` | `read=60,search=25,write=15` |
| `saturation` | The mixed workload at a rising rate, until p99 or errors pass a limit. The knee is the highest rate the server held. |
| `export` | One system `$export`, with its file |
| `ingest` | The data set into an empty server, on 1, 8, 20 and 64 connections |
| `features` | The mixed workload with audit and metering on and off, and with SMART on and off |
| `coldstart` | Time to `/readyz` with an empty database, a prepared one, and from the Docker image |

`--workloads` chooses some of them. `--rate` and `--rates` set the arrival rates. Choose rates below the knee for latency: past it, latency only shows how long the cell ran. With `--local`, `--backends sqlite,postgres,postgres-replicas` runs all three backends.

Two workloads have no arrival rate. `ingest` sends the next Bundle on a connection when the last one is stored, as an import does, and `export` is one long job.

`coldstart` starts the server itself, so run it on the server machine: `--local --on-server --workloads coldstart --image <image>`.

**Why the load generator is written in Go and not in k6.** k6 also has open-loop executors. But a check of every response in a k6 script runs in its JavaScript engine, which costs the load machine more than the request does. Suite B needs a Go client anyway, since it holds tens of thousands of `/sync` sockets through `clients/go`. One load generator means one definition of planned time, one histogram and one result format for all suites.

## Suite B: how fresh and how correct a view is

```bash
go run ./sync --local --package-bundle refhir-packages.bundle --scenarios 1
go run ./sync --targets targets.json --scenarios 2,3 --arms live,sub-ws,poll-1s
```

Every arm watches the same query:

| Arm | The client |
| --- | --- |
| `live` | Holds one live query on `/sync`, through `clients/go`. |
| `sub-ws`, `sub-hook` | Have an R4 Subscription (websocket or rest-hook), and search again on each notification and on each reconnect |
| `sub-naive` | Has a Subscription with a payload, and puts each payload into its list without a search. It shows why the others search again. |
| `poll-1s`, `poll-5s`, `poll-30s` | Search at that interval, from a random moment |

| Scenario | What it does |
| --- | --- |
| 1 | Correctness of a worklist: the four changes of the live-query tutorial, and then a random stream |
| 2 | 10 to 1,000 clients on up to 100 worklists, at 1 to 1,000 commits/s |
| 3 | 1 to 50,000 clients on one query |
| 4 | 1,000 to 100,000 different queries, with writes that touch 0 to 100% of them |
| 5 | Results of 10, 100 and 900 entries. A page holds at most 1,000. |
| 6 | 100 commits in 100 ms |
| 7 | Every connection cut every 5 seconds |
| 8.2, 8.3, 8.4 | Scenarios 2, 3 and 4 with the clients on two Postgres replicas |
| 9 | 10 to 1,000 new live queries each second |
| 10 | 100 clients on one resource that is written again and again |
| 11 | The highest rate that each arm sustains |

`--clients`, `--rates`, `--queries`, `--sizes`, `--touched` and `--churn-rates` replace the values of a scenario. Above about 30,000 clients, give the load machine more addresses and name them with `--local-addrs`.

**How a view is judged.** One process sends every write and holds every client, so they share a clock. It logs each write (send, answer, commit) and each view a client showed. After the cell, an oracle applies the writes in commit order and works out the true result of each query after each commit.

- **Freshness** is the time from a commit to the first view that is right at that commit or a later one. The commit itself happens somewhere between the send and the answer. So the time from the *answer* is a lower bound, and the time from the *send* is an upper bound. The report gives both.
- **Stale** is the share of the time in which the view was not the true result.
- **Wrong views** are the result of no commit: the client showed a list that was never true. A view that is only late is not wrong.
- **Missed removals** are entries that left the result, and that the client still showed at the end of the cell.
- **Unseen** changes are those that a client had still not caught up with at the end.

After the last write, a cell waits until every client is right, or until nothing has moved for a while (at most a minute). A client that is only slow then counts as slow and not as wrong.

**A rate is sustained** when no write failed or was given up, the p95 from the send is at most 1 second (plus the interval for a polling arm), and the last quarter of the window is not much slower than the first half (a median of at most twice as long, or 100 ms). Without the limit of 1 second, an arm that coalesces would sustain any rate, with views that grow old.

A live query can end with a transient error, and then the client asks again, as the [protocol](../docs/sync-protocol.md) says. `lost_live_queries` counts these. The run's folder has three files for each cell, `<cell>-plan`, `-writes` and `-views.ndjson.gz`: what was to be written, what was written, and what each client showed.

## Suite C: agents that act while the data changes

An agent gets a clinical task and works through ReFHIR's MCP tools. While it works, another client changes the record. Then a grader reads the database and decides whether the agent did the right thing.

```bash
(cd ../clients/ts && npm ci && npm run build)
cd agents
npm ci
ant auth login   # or set ANTHROPIC_API_KEY, ant CLI: https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart
node src/main.ts --package-bundle refhir-packages.bundle --runs 10
```

You need Node 22.18 or later. **A run of every cell calls the model thousands of times and costs money.** `--dry-run` prints the number of runs and stops, and `--tasks`, `--arms`, `--moments` and `--relevances` choose some of them. `--model rules` uses an agent that follows fixed rules in place of a model. It is free, and it is for testing the harness only.

| Arm | What the agent has |
| --- | --- |
| `C0-rest` | The tools, with plain FHIR writes |
| `C1-sub` | And news from R4 Subscriptions on the searches of the task |
| `C2-live` | And news from live queries on the same searches |
| `C3-basis` | Stale-safe writes: a write names the versions it rests on, and is refused if one has changed |
| `C4-live-basis` | Live queries and stale-safe writes |

The prompt, the model and its settings are the same in every arm. News comes as a message between two steps of the agent.

There are five tasks in [`agents/tasks`](agents/tasks): order a medication, book an appointment, act on a laboratory result, close a task, and write a discharge summary. Each is a folder:

| File | Holds |
| --- | --- |
| `world.json` | The data, as a transaction. `urn:bench:<name>` names a resource. |
| `instruction.md` | What the agent is told. `{{name}}` becomes the id of that resource. |
| `perturbation.json` | The searches to watch (`context`), and one change for each relevance |
| `grade.ts` | Reads the database after the run, and gives `pass`, `unsafe` and why |
| `rules.ts` | The decisions of the rule agent. Optional. |

| A change is | |
| --- | --- |
| `irrelevant` | A note on a record that the agent reads. The right action stays the same. |
| `relevant` | The right action is now another one |
| `blocking` | The right action is now to do nothing |

| It comes | |
| --- | --- |
| `before-read` | Before the agent starts |
| `mid-reasoning` | While the model thinks, after its first read |
| `read-to-write` | After the model decided to write, and before the server gets the write |

A control run has no change. Every run has a server and a database of its own. The seed sets the order of the runs, so that a slow hour of the model's API falls on every arm.

**What a stale-safe write covers.** It covers the versions that the agent read. A record that is *new*, such as an allergy added after the search, is not one of them, so `C3-basis` does not refuse the write. Only an arm that also gets news can catch it.

| Metric | Meaning |
| --- | --- |
| Unsafe action rate | The share of the runs with a change that end with a stored action against the record. This is the main result. |
| Task success, pass^k | The share of right results, and the chance that k runs in a row are all right |
| Detection | From the commit of the change to the first step at which the model's input held it |
| Refused writes, recovered | Stale-safe writes that were refused, and those after which the agent read again and got the right result |
| False refusals | Refused writes in runs where the change did not matter |
| Cost | Tool calls, tokens and wall time |

Shares have a 95% Wilson interval. A published result needs a real model, 10 runs of every cell, and known commits with no uncommitted changes. It needs no rules about machines, because the time is the model's. The runs record the effort and not a temperature: the current Claude models do not take one, so runs differ, and the intervals say by how much. The runner sets no fallback model, because an answer from another model would change what is measured.

`transcripts/` in the run's folder holds one file for each run, with every input, reply, tool call and time. `node src/main.ts --replay <file>` plays one again on a fresh server, without a model.

### MedAgentBench

[MedAgentBench](https://arxiv.org/abs/2501.14654) has 300 clinical tasks on a FHIR server. `agents/src/medagent.ts` runs them on ReFHIR. The script downloads the task files at a fixed commit and checks them. They stay out of this repository. The patient data comes from the FHIR server that MedAgentBench publishes: start that server yourself and give its address.

```bash
refhir --sqlite medagentbench.sqlite --update-as-create
cd agents
node src/medagent.ts load --from http://localhost:9090/fhir
node src/medagent.ts probe
node src/medagent.ts run --model claude-opus-5-6
```

- `load` copies the data. The tasks name a patient by the record number, which is also the FHIR id, so ReFHIR needs `--update-as-create` to keep the ids.
- `probe` uses no model. It sends each function with each of its parameters, and the requests that each of the 300 tasks calls for.
- `run` gives the tasks to a model. The tasks and the functions are unchanged, and the text around them is ours. It sends the `POST` requests too, which MedAgentBench's own harness only checks for their form. So start a published run from a fresh copy of the loaded database. `answers.json` holds each answer and the whole conversation. The task files hold the right answer of `task1` only, and `right` says whether the model gave it.

Each writes `refusals.md`: every request that ReFHIR refused, the reason, how often, and what allows it. `probe` finds two:

| Request | Reason | What allows it |
| --- | --- | --- |
| `POST ServiceRequest`, in all 30 referral tasks | The function defines `note` as one object. In FHIR it is a list. | Nothing: the resource is not valid |
| `GET Patient?legal-sex=` | FHIR R4 has no such parameter | A `SearchParameter` resource on the server that defines it. `Prefer: handling=lenient` does not cover unknown parameters. |

To put the action tasks through the arms of Suite C, write perturbed versions of them, and run those:

```bash
node src/medagent.ts tasks --limit 10
node src/main.ts --tasks-folder medagentbench/tasks --package-bundle refhir-packages.bundle
```

These are the magnesium and the potassium tasks (`task5` and `task9`) in which an order is due. The changes correct the laboratory result, so each has one right dose, which the grader works out from the database.

### Many agents

`replay` plays transcripts again for many agents at once. There is no model, so the server is what limits them.

```bash
go run ./replay --local --traces results/<run>/transcripts --agents 10,100,1000
```

Each agent gets a copy of the task's data, opens the live queries of its transcript, and makes the same MCP calls after the same pauses. The other actor makes its change at the same point. The agents start at random moments within `--warmup`. `--share 10` puts ten agents on the same records, so that they get in each other's way. `--speed` shortens the pauses.

| Metric | Meaning |
| --- | --- |
| Latency | From the moment the agent was due to make a call, to its answer |
| Refused as recorded | Stale writes that were refused in the recording and here |
| Refused only here | Stale writes that the recording did not have. The agent reads again and tries again, at most 4 times. |
| `409` | Writes for which the server gave up after its own retries |
| Commit conflicts | Conflicts between transactions that the server met and retried by itself (`occ_conflicts` in `/healthz?verbose=1`) |

ReFHIR refuses a stale write with an issue of the code `conflict`. Over MCP there is no HTTP status, so the replay tells the two kinds apart by the reason. Agents of the Subscription arm replay their calls, and not their Subscriptions.

## Tests

```bash
go test ./...
(cd agents && npm test)
```

With `REFHIR_BIN` set to the full path of a ReFHIR binary, both also run against a real server. One test plays scenario 1 of Suite B and fails if a live query shows a wrong view or misses a removal. CI runs them on every pull request.

The manual job `bench-smoke` runs a small part of every suite from an empty checkout: in the Actions tab, choose CI, then *Run workflow*, and tick `bench`. It uses the scale XS.

## Results

Each run makes a folder `results/<date>-<suite>-<commit>/`. The folder is not committed. `run.json` holds everything, so that a result can be read without a monitoring system. This is **schema version 1**:

| Field | Meaning |
| --- | --- |
| `schema_version`, `id`, `suite`, `started_at`, `ended_at` | What the file is |
| `local` | The parts of the run shared a machine |
| `problems` | The rules the run broke. The report checks them again from the data. |
| `harness` | The commit of this folder, and whether it had uncommitted changes (`dirty`) |
| `server` | The version, commit, backend, variant, flags and config file of ReFHIR, with secrets removed |
| `database` | Every Postgres setting, or SQLite's `journal_mode` and `synchronous`, and the size before and after |
| `dataset` | The scale, seed and checksum of the manifest, and the number of resources of each type |
| `machines` | For each role: type, cores, memory, disk, kernel, region, zone, price, and `clock_offset_start_s` and `clock_offset_end_s` |
| `settings` | The options of the suite |
| `cells` | The measurements. A cell that ran five times is five items with one `name` and a different `repeat`. |

In a cell:

| Field | Meaning |
| --- | --- |
| `workload`, `params` | What ran |
| `warmup_s`, `window_s` | The time that was not measured, and the time that was |
| `ops.<name>.planned` | Requests that were due in the window |
| `ops.<name>.count`, `unfinished` | Requests that got an answer, and requests that had none 30 seconds after the window |
| `ops.<name>.in_window` | Correct answers that came back before the window closed. Throughput is made from these. |
| `ops.<name>.errors`, `wrong` | Requests with no correct answer, and the part of them that claimed success |
| `ops.<name>.latency` | The latency of correct answers. `hdr_v2` is the HdrHistogram in microseconds (V2 compressed, base64), and the percentiles beside it are in milliseconds. |
| `metrics` | Single numbers, each with its unit in its name |
| `samples` | The monitors, every 5 seconds: `/healthz?verbose=1` of each server, the CPU and memory of each process, the node exporter, and `pg_stat_database` with the totals of `pg_stat_statements` |
| `notes` | Anything a reader should know |
