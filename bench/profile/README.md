# Profile search on AWS

This guide records a CPU profile of the ReFHIR server while it serves the Suite A `search` workload at scale S. It also counts the work of each search case. Use it to find where search time goes after a planner change.

**The machines cost money until you remove them.** Get approval for the AWS run before you start.

## What you need

- The two machines of Suite A: the server (`m8id.2xlarge`) and the load machine. [Set up the machines](../README.md#set-up-the-machines) describes them.
- The S data set in the research bucket. [Keep the data sets in S3](../README.md#keep-the-data-sets-in-s3) describes it.
- A Linux build of `refhir` with debug line tables and frame pointers. A release build without symbols gives a profile of addresses.

## Build the server for profiling

Build on a Linux machine with the same CPU architecture as the server:

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only RUSTFLAGS="-C force-frame-pointers=yes" \
    cargo build --release -p refhir
```

The binary is `target/release/refhir`. Frame pointers cost about 1% of CPU time. Do not publish benchmark numbers from this build.

## Start the machines

1. Start the machines:

   ```bash
   bench/infra/aws.sh up
   ```

2. Install the profiling build and the S data set with SQLite:

   ```bash
   bench/infra/setup.sh --refhir target/release/refhir --refhir-commit "$(git rev-parse --short HEAD)" \
       --packages refhir-packages.bundle --build-dataset S --backend sqlite
   ```

3. On the server machine, install `perf` and `inferno`:

   ```bash
   sudo apt-get install -y linux-tools-common "linux-tools-$(uname -r)"
   sudo sysctl kernel.perf_event_paranoid=1 kernel.kptr_restrict=0
   cargo install inferno
   ```

## Count the work of each search

The counts do not depend on the machine. Record them once for each build.

1. On the server machine, restart the server with the work header on:

   ```bash
   sudo /opt/refhir-bench/server.sh stop
   cd /data/run
   REFHIR_SEARCH_WORK_HEADER=1 REFHIR_ALLOW_UNAUTHENTICATED=1 \
       nohup setsid /opt/refhir-bench/refhir --config refhir.toml --bind 0.0.0.0:8080 \
       --export-dir export --sqlite refhir.sqlite > refhir.log 2>&1 < /dev/null &
   ```

2. Copy the script to the load machine:

   ```bash
   scp -i "$BENCH_SSH_KEY" bench/profile/count_work.py "$BENCH_SSH_USER@<load>:/opt/refhir-bench/"
   ```

3. On the load machine, send each case of the manifest one time:

   ```bash
   cd /opt/refhir-bench
   python3 count_work.py dataset/manifest.json http://<server>:8080 S > work-S.jsonl
   ```

   Each line has the total, the ids of the page, and the counters of the `x-refhir-search-work` header.

4. On the server machine, stop the server:

   ```bash
   kill "$(pgrep -f /opt/refhir-bench/refhir | head -1)"
   ```

   The harness starts it again, without the header, at the start of each cell.

## Record the profile

1. On the load machine, start the `search` workload at a rate below the knee. Use the rate of the first cloud run, so that the profile shows the same load:

   ```bash
   cd /opt/refhir-bench && set -a && . ./hosts.env && set +a
   ./rest --targets targets.json --reset ./reset.sh --dataset dataset \
       --workloads search --rate 150 --window 180s --repeats 1
   ```

2. On the server machine, wait 30 seconds after the cell starts. The reset starts a new server process for the cell, so find its process id then. Record 60 seconds of CPU samples:

   ```bash
   pid=$(pgrep -f /opt/refhir-bench/refhir | head -1)
   sudo perf record -F 199 --call-graph fp -p "$pid" -o search.perf.data -- sleep 60
   ```

3. Make the flame graph:

   ```bash
   sudo perf script -i search.perf.data | inferno-collapse-perf > search.folded
   inferno-flamegraph < search.folded > search.svg
   ```

The workload sends the six kinds of search at the same rate, so the profile shows all of them. The harness refuses a manifest that lacks one of the kinds. To tell the kinds apart, use the counts of `work-S.jsonl`.

## Read the profile

Look at the share of these frames in `search.svg`:

| Frame | What it means |
|---|---|
| `page_by_checking` and `row_matches` | Rows decoded and checked in memory |
| `index_scan_ids` and `merge_scanned` | Index rows listed for a page or a total |
| `index_scan_ids_counted` | The first rows of a page, and the matches counted in storage for `total` |
| `entries_json` | Documents of the page read by id |
| `include_entries` | Resources that `_include` and `_revinclude` add |
| `serde_json` | JSON decode and encode |

Compare the counts in `work-S.jsonl` with the profile. A case whose `rows` or `decoded` is much larger than its page reads too much.

## Copy the results and stop

1. Copy `search.svg`, `search.folded`, and `work-S.jsonl` to your computer or to the research bucket.
2. Remove the machines:

   ```bash
   bench/infra/aws.sh down
   ```
