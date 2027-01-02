# bench: the benchmark harness

This folder measures ReFHIR for published results. It has four suites:

| Suite | Question | Program |
| --- | --- | --- |
| A | How fast is ReFHIR on a standard FHIR workload? | [`rest/`](rest) |
| B | How fresh and how correct is a view from a live query, an R4 Subscription, or polling, and what does each cost? | [`sync/`](sync) |
| C | What does an AI agent do when the data changes while it works? | [`agents/`](agents), [`replay/`](replay) |
| D | What does each deployment size need, and which options of ReFHIR v1 pay off? | [`rest/`](rest), [`sync/`](sync), [`feed/`](feed). See [`SUITE-D.md`](SUITE-D.md). |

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

The program prints one line for each cell and writes `results/<date>-rest-sqlite-<commit>/run.json`. To turn a result into tables and charts:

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
- In Suite A, the hourly price of each machine other than the load machine is known.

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
| M1 | 100,000 | Suite D: one year of history, and eight tenants |
| L | 1,000,000 | optional |

The data comes from [Synthea](https://github.com/synthetichealth/synthea) at a fixed version, seed, date and time zone, so the same script gives the same data everywhere. [`data/synthea.properties`](data/synthea.properties) holds the settings. The script writes these files to `data/sets/<scale>/`:

- `manifest.json`: the number of resources of each type, the size, and every benchmark search with its number of matches. The matches are counted in the files, not asked of the server.
- `manifest-d.json`: the searches of Suite D, with their numbers of matches. It is a separate file, so `manifest.json` and the keys of the data sets in S3 stay the same. To add it to an existing data set, run `go run ./data manifest-d --dir data/sets/<scale>`.
- `tenants.json`, at M1 only: the shards of each tenant. M1 has three tenants of 30,000 patients and five of 2,000. `tenants/<name>/` holds the manifests of each tenant.
- `refhir.sqlite` and `refhir.dump`: a prepared database for each backend, checked against the manifest. A `.packages` file beside each one names the FHIR packages it holds. A run has to use the same packages.
- `load-<backend>.json`: how the load went, with every Bundle the server refused and why. ReFHIR refuses none.

A patient is about 1,400 resources and 2 MB. Through the API, a load takes the number of resources divided by the ingest rate that Suite A reports, so a large set needs days. `prepare` loads each database with [`refhir import`](../docs/import.md) and then starts the server on it. `--import off` loads through the API, and `--import auto` uses the import only for scales whose name starts with M or L. `load-<backend>.json` says which method made the database. `--no-prepare` makes the data without the databases, and `--jobs` sets how many shards are generated at once. `--settings` prints the settings of a build and builds nothing. To pass options to the server that prepares the databases, put them after `--`, such as `-- --package-bundle refhir-packages.bundle`.

Each manifest has a `version`, which changes when a change to the harness can change an expected number of matches. `go run ./data stale --dir data/sets/<scale>` lists the manifests that are missing or have another version. To write them again, run `go run ./data manifest --dir data/sets/<scale>`.

When a database does not give the numbers of matches in `manifest.json`, `prepare` keeps the database and writes `<database>.unchecked` beside it. The error gives the path of the database. To check it again without a new load, correct `manifest.json`, then run `go run ./data prepare --check --dir data/sets/<scale>` with the same `--backends`.

## Set up the machines

[`infra/`](infra) has scripts for AWS. **The machines cost money until you remove them.**

```bash
bench/infra/aws.sh up          # server, database and load machines in one zone
bench/infra/setup.sh --refhir ./refhir --refhir-commit abc1234 \
    --packages refhir-packages.bundle --dataset bench/data/sets/S --backend postgres
```

`refhir` is a Linux build, and `refhir package-bundle --out refhir-packages.bundle` makes the packages file. A release image holds both. For replicas, use `REPLICAS=2` with `aws.sh up` and `--backend postgres-replicas`. For a SQLite run, `DATABASE=0` with `aws.sh up` makes no database machine.

`aws.sh up` writes the on-demand Linux price of each machine to `infra/hosts.env`, for the cost column. It asks the AWS Price List API first. The API needs `jq` and the permission `pricing:GetProducts` in `us-east-1`. If the API gives no price, `aws.sh` uses [`infra/prices.tsv`](infra/prices.tsv). If neither has a price for an instance type, `aws.sh up` stops before it makes a machine. To add a type, add a row to `prices.tsv` from the [on-demand prices](https://aws.amazon.com/ec2/pricing/on-demand/), with the date that you checked it.

The default is 8 vCPU and 32 GB with a local NVMe disk for the server and for Postgres 17, and 16 vCPU for the load machine. [`infra/postgres.conf`](infra/postgres.conf) holds the Postgres settings. On another provider, write `hosts.env` yourself: `aws.sh` shows its lines.

For Suite D, `SETUP=` chooses the machines of a setup in `eu-north-1`. Each setup fits in a quota of 16 vCPU, and `aws.sh` refuses a set of machines above `QUOTA`:

| `SETUP` | Machines |
| --- | --- |
| `small-sqlite` | m8id.xlarge server, c7i.xlarge load |
| `small-postgres` | m8id.xlarge server, i4i.xlarge Postgres, c7i.xlarge load |
| `medium-one` | m8id.2xlarge server, i4i.xlarge Postgres, c7i.xlarge load |
| `medium-two` | m8id.xlarge primary and replica, i4i.xlarge Postgres, c7i.xlarge load |
| `m1-build` | one c6i.4xlarge with an 800 GB disk, to build M1 with nothing else running |

`setup.sh` ends with the commands to run on the load machine. `--reset ./reset.sh` lets a suite put the prepared database back and change the server's configuration between cells.

The machines talk over a private network without TLS. `clients/go` refuses cleartext to a host that is not loopback, unless the targets file has `"cleartext": true`. `reset.sh` writes this key. If you write a targets file yourself for such machines, add the key.

```bash
bench/infra/aws.sh down        # removes every machine that `up` made
```

To build the data set on the load machine and keep it after `aws.sh down`, use the [research bucket](#keep-the-data-sets-in-s3).

## Keep the data sets in S3

A data set at scale S is about 30 GB with both databases. The research bucket keeps the data sets and the results for all research work, so a new set of machines does not build them again.

### Create the bucket

Do this one time for each AWS account:

```bash
bench/infra/bucket.sh create
```

The command makes these resources:

- The bucket `haihq-research-<account-id>` in `us-east-1`. It is private, and S3 encrypts it with its own keys (SSE-S3). Versioning is off. A lifecycle rule removes the parts of a stopped upload after 7 days. To use another name, set `BUCKET`.
- The IAM role and instance profile `refhir-bench-research`. They can read and write the `bench/` prefix of the bucket, and nothing else. They cannot delete.

You can run the command again. It changes only what is missing or different. `aws.sh up` gives the instance profile to each machine and writes `BENCH_BUCKET` to `hosts.env`. `aws.sh down` does not remove the bucket, the role, or the instance profile.

To see the AWS commands without running them, put `DRY_RUN=1` before `bucket.sh`, `aws.sh`, or `setup.sh`.

### Build the data set on the load machine

```bash
bench/infra/aws.sh up
bench/infra/setup.sh --refhir ./refhir --refhir-commit abc1234 \
    --packages refhir-packages.bundle --build-dataset S --backend postgres
```

With `--build-dataset` in place of `--dataset`, `setup.sh` does these steps:

1. On the load machine, it installs Java 17 and Docker. The machine runs the `data` program that `setup.sh` builds, so it does not need Go.
2. It gets the Synthea output from the bucket. If the bucket does not have it, the load machine runs `build.sh S --no-prepare --jobs <cores>` and uploads the output.
3. It gets the prepared databases for this ReFHIR version and this packages bundle from the bucket. If the bucket does not have them, the load machine prepares them and uploads them. With `--backend postgres` or `postgres-replicas`, it prepares only `refhir.dump`. With `--backend sqlite`, it prepares only `refhir.sqlite`. If the key holds only the other database, the load machine prepares the missing one and adds it to the key.
4. The server gets `refhir.sqlite` from the bucket, and the database machine gets `refhir.dump`. The load machine does not copy them, so it needs no SSH access to the other machines for this step.

If the connection stops, run `setup.sh` again. It uses each part that is already in the bucket or on the machine. The load machine has a 200 GB disk for the build. `LOAD_DISK` sets another size.

### Keys

| Key | Holds | A new key comes with |
| --- | --- | --- |
| `bench/datasets/synthea/<scale>/<synthea-version>-seed-<seed>/` | The Synthea output, `settings.json`, and `manifest.json` | Another Synthea version or seed in `data/build.sh` |
| `bench/datasets/prepared/<scale>/<refhir-version>-<commit>/<packages-sha256>/` | `refhir.sqlite`, `refhir.dump`, their `.packages` files, the `load-*.json` files, and `manifest.sha256` | Another ReFHIR commit or another packages bundle |
| `bench/results/<run-folder>/` | One results folder | Each run |

- A key is complete when it holds `SHA256SUMS`. An upload writes that file last, so a stopped upload is not used.
- Each download is checked against `SHA256SUMS`. A file that does not match stops the setup.
- The setup compares the `settings.json` of the Synthea key with the output of `build.sh <scale> --settings`. If the date or the zone is different, the setup stops.
- If the manifests of the Synthea key are missing or from an older harness, the load machine writes them again. It also writes its own `SHA256SUMS` again. The bucket keeps its copy. To replace the copy in the bucket, run `s3.sh dataset <scale> --put-manifest` as root on the load machine.
- `manifest.sha256` is the SHA-256 of the `manifest.json` that the databases were prepared from. If it does not match the Synthea key, the setup stops. A key prepared from a manifest that differs from the new one in its version only is used.
- The load machine records the key of its prepare files in `dataset/prepared.key`. Before it uses any of them, it compares that key with the new one. It removes the prepare files of another key, and the prepare files that have no recorded key.
- A database that the load machine saved earlier for the same key, but did not check against the current `manifest.json`, is checked again. It is not loaded again.
- `<refhir-version>` comes from `refhir --version`. A build between two releases reports the last release, so use a release build. A release that adds a migration, such as 0.2.1, gets a new key, and the load machine prepares the databases again.
- `<packages-sha256>` is the SHA-256 of the packages bundle. It is the same value as the `.packages` files.

To remove a key, use your own AWS sign-in, because the machines cannot delete. Check the key before you remove it: versioning is off, so you cannot get it back.

```bash
aws s3 rm --recursive s3://haihq-research-<account-id>/bench/datasets/prepared/S/0.2.1-<commit>/<packages-sha256>/
```

### Upload the results

`setup.sh` prints this command with the run commands. On the load machine, after a run:

```bash
./s3.sh results results/<folder>
```

`s3.sh results` refuses a key that holds the `run.json` of another run, with another `id` or `started_at`. To upload that folder, rename it, then run the command again.

To get a results folder on your own machine:

```bash
aws s3 sync s3://haihq-research-<account-id>/bench/results/<folder>/ bench/results/<folder>/
```

### Cost

These are the `us-east-1` prices at the time of writing. Check the [S3 prices](https://aws.amazon.com/s3/pricing/) before you plan a budget.

| Item | Price | Scale S |
| --- | --- | --- |
| S3 Standard storage | $0.023 for each GB each month | About $0.70 each month for 30 GB. Each new prepared key adds the size of its two databases. |
| Transfer between S3 and EC2 in one region | Free | Free |
| Requests | $0.005 for each 1,000 uploads, $0.0004 for each 1,000 downloads | Less than $0.05 for each data set |
| Transfer from S3 to the internet | $0.09 for each GB | Results only. They are small. |
| The 200 GB disk of the load machine | $0.08 for each GB each month (gp3) | About $0.02 each hour, while the machine exists |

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

Some Synthea Bundles hold more than 10,000 entries, the default of `[server] max_bundle_entries`. The harness's server config sets it to 1,000,000, so that the server takes every file. `server.config` in `run.json` records the value. `refhir import` has no entry limit.

`--ingest-timeout` sets how long an ingest Bundle waits for its answer. The default is 10 minutes. A Bundle without an answer in this time counts as failed, and the cell goes on.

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
| 6 | 100 commits in 100 ms, every 5 seconds: 100 patients join, and the next burst makes them leave |
| 7 | Every connection cut every 5 seconds |
| 8.2, 8.3, 8.4 | Scenarios 2, 3 and 4 with the clients on two Postgres replicas |
| 9 | 10 to 1,000 new live queries each second |
| 10 | 100 clients on one resource that is written again and again |
| 11 | The highest rate that each arm sustains, with writes that only rename patients on worklists |

`--clients`, `--rates`, `--queries`, `--sizes`, `--touched` and `--churn-rates` replace the values of a scenario. Above about 30,000 clients, give the load machine more addresses and name them with `--local-addrs`.

The `sub-hook` receiver listens on the address of the load machine on the route to the server, and the Subscriptions name that address. To listen on another address, use `--hook-listen`. If the server reaches the receiver at another address, give it with `--hook-url`.

**How a view is judged.** One process sends every write and holds every client, so they share a clock. It logs each write (send, answer, commit) and each view a client showed. After the cell, an oracle applies the writes in commit order and works out the true result of each query after each commit.

- **Freshness** is the time from a commit to the first view that is right at that commit or a later one. The commit itself happens somewhere between the send and the answer. So the time from the *answer* is a lower bound, and the time from the *send* is an upper bound. The report gives both.
- **Stale** is the share of the time in which the view was not the true result.
- **Wrong views** are the result of no commit: the client showed a list that was never true. A view that is only late is not wrong.
- **Missed removals** are entries that left the result, and that the client still showed at the end of the cell.
- **Unseen** changes are those that a client had still not caught up with at the end.

After the last write, a cell waits until every client is right, or until nothing has moved for a while (at most a minute). A client that is only slow then counts as slow and not as wrong.

**A rate is sustained** when no write failed or was given up, the p95 from the send is at most 1 second (plus the interval for a polling arm), and the last quarter of the window is not much slower than the first half (a median of at most twice as long, or 100 ms). Without the limit of 1 second, an arm that coalesces would sustain any rate, with views that grow old. The writes rename patients and never move one on or off a worklist. A missed removal makes a view old until a later write heals it, so with removals a Subscription arm would sustain no rate at all. Scenarios 1 and 6 measure removals.

A live query can end with a transient error, and then the client asks again, as the [protocol](../docs/sync-protocol.md) says. `lost_live_queries` counts these.

A server that is busy can refuse a request with `503` or `429` and change nothing. While the clients connect, each client sends a refused request again: the first search, the Subscription, the websocket, or the `/sync` connection. It waits at least as long as `Retry-After` asks, and the wait grows after each refusal. After 2 minutes of refusals, the cell fails. `start_retries` counts these requests. A checkpoint read that the server refuses is sent again in the same way, and `checkpoint_retries` counts it. In scenario 9, a refusal is a result, because the time to the first result is what the scenario measures. The run's folder has three files for each cell, `<cell>-plan`, `-writes` and `-views.ndjson.gz`: what was to be written, what was written, and what each client showed.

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

## Suite D: what each deployment size needs

Suite D measures plain ReFHIR at a small and a medium tier, and compares each option of ReFHIR v1 with it. An **arm** is a server configuration. `--arms` runs the workloads once for each arm, on a server of its own.

```bash
go run ./rest --targets targets.json --reset ./reset.sh --dataset data/sets/M1 --tier medium \
    --arms database,text-rows --workloads search-d,search-knee,parity,search-writes,paging,saturation
go run ./sync --targets targets.json --reset ./reset.sh --tier medium --scenarios 12 --server-arm commit-stream
go run ./feed --targets targets.json --reset ./reset.sh --restart ./restart.sh --tier medium --server-arm feed
```

An arm turns an option on with configuration only. If the server does not have the option, the arm does not run. The run then writes a `run.json` with the arm's `status` set to `not run` and the reason, and the program goes on. [`SUITE-D.md`](SUITE-D.md) says how to run each sub-suite, and which arms wait for which option.

## Tests

```bash
go test ./...
(cd agents && npm test)
```

With `REFHIR_BIN` set to the full path of a ReFHIR binary, both also run against a real server. One test plays scenario 1 of Suite B and fails if a live query shows a wrong view or misses a removal. CI runs them on every pull request.

The manual job `bench-smoke` runs a small part of every suite from an empty checkout: in the Actions tab, choose CI, then *Run workflow*, and tick `bench`. It uses the scale XS.

## Results

Each run makes a folder `results/<date>-<suite>-<tag>-<commit>/`, such as `results/2026-12-30-rest-small-postgres-6da3a14/`. The tag is the setup (`BENCH_SETUP`, `--setup`, or the `setup` of the targets file) and the backend, so that runs of one day on other machines get other names. Suite C names its folder without the tag. The folder is not committed. `run.json` holds everything, so that a result can be read without a monitoring system.

The harness writes `run.json` after each cell, through a temporary file and a rename, so that a reader never sees part of the file. Until the last cell, `unfinished` is `true`. If a run stops, for example on an error or on `systemctl stop`, `run.json` keeps the cells that finished.

After a cell with requests that got no answer, the harness checks that the server still runs. It asks the hostd of each server machine whether the `refhir` process runs, and waits up to two minutes for `/readyz`. If the server is down, the harness gives the cell a `problem`, writes `run.json`, and stops the run with an error. In Suite D, the next arm then starts a server of its own. The report leaves out the numbers of a cell with a `problem`, and lists the cell as a reason not to publish.

This is **schema version 1**:

| Field | Meaning |
| --- | --- |
| `schema_version`, `id`, `suite`, `started_at`, `ended_at` | What the file is |
| `local` | The parts of the run shared a machine |
| `problems` | The rules the run broke. The report checks them again from the data. |
| `unfinished`, `stop_reason` | The harness has not run every cell, and why the run stopped before its end |
| `harness` | The commit of this folder, and whether it had uncommitted changes (`dirty`) |
| `server` | The version, commit, backend, variant, flags and config file of ReFHIR, with secrets removed |
| `database` | Every Postgres setting, or SQLite's `journal_mode` and `synchronous`, and the size before and after |
| `dataset` | The scale, seed and checksum of the manifest, and the number of resources of each type |
| `machines` | For each role: type, cores, memory, disk, kernel, region, zone, `price_per_hour`, and `clock_offset_start_s` and `clock_offset_end_s`. `price_source` is `api` (the AWS Price List API) or `table` (`infra/prices.tsv`), and `price_date` is the day of the lookup or the day the row was checked. |
| `settings` | The options of the suite |
| `tier`, `setup` | Suite D: the tier (`small` or `medium`) and the machines (`SETUP` of `aws.sh`) |
| `arm` | Suite D: the arm's `name`, its `options` with the config and version of each, its `status` (`ran` or `not run`), and the `reason` when it did not run |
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
| `samples` | The monitors, every 5 seconds: `/healthz?verbose=1` of each server, the CPU and memory of each process, the node exporter, `pg_stat_database` with the totals of `pg_stat_statements`, and `disks`: the bytes of the database and the search index folders of each machine |
| `notes` | Anything a reader should know |
| `problem` | Why the cell is not a result, such as a server that stopped during it |

### Add prices to a finished run

To add prices to a run that has none, give the price table to the report:

```bash
go run ./report --prices infra/prices.tsv --out report-out results/<folder>
```

The report fills only the prices that the run does not have. It does not change `run.json` or a measured number. Under the cost table, the report marks each added price as added after the run.
