#!/usr/bin/env bash
# Starts or stops ReFHIR on a server or replica machine. reset.sh runs it, with the settings as
# NAME=value lines on standard input, so that no secret is in a process list or in a file others
# can read.
#   server.sh stop
#   server.sh start
#   server.sh restart soft|hard   stops it (SIGTERM, or SIGKILL when hard) and starts it again on
#                                 the same database, with the settings of the last start
#   server.sh running      fails when the server has ended
set -euo pipefail
dir=${BENCH_DIR:-/opt/refhir-bench}
data=${BENCH_DATA:-/data}/run
pidfile=$data/refhir.pid

stop() {
  [ -e "$pidfile" ] || return 0
  pid=$(cat "$pidfile")
  [ "${1:-soft}" != hard ] || kill -KILL "$pid" 2> /dev/null || true
  if kill -TERM "$pid" 2> /dev/null; then
    for _ in $(seq 1 300); do kill -0 "$pid" 2> /dev/null || break; sleep 0.1; done
    kill -KILL "$pid" 2> /dev/null || true
  fi
  rm -f "$pidfile"
}

case "$1" in
  stop) stop ;;
  running) grep -q . "/proc/$(cat "$pidfile")/cmdline" ;; # a process that ended has none
  restart)
    [ -e "$data/start.env" ] || { echo "server.sh: no earlier start to repeat" >&2; exit 1; }
    stop "${2:-soft}"
    sed 's/^BENCH_STATE=.*/BENCH_STATE=keep/' "$data/start.env" | "$0" start
    ;;
  start)
    umask 077
    mkdir -p "$data"
    cat > "$data/start.env.new"
    mv "$data/start.env.new" "$data/start.env"
    set -a
    # shellcheck source=/dev/null
    . "$data/start.env"
    set +a
    stop
    # The config comes in base64: it has lines and quotes of its own.
    { echo "$BENCH_CONFIG_B64" | base64 -d | sed "s#{data}#$data#g"; printf '\n[conformance]\npackage_bundle = "%s/refhir-packages.bundle"\n' "$dir"; } > "$data/refhir.toml"
    flags=(--config "$data/refhir.toml" --bind "0.0.0.0:8080" --export-dir "$data/export")
    if [ "$BENCH_STATE" != keep ]; then rm -rf "$data/search"; fi # a search index of the last start
    if [ "$BENCH_BACKEND" = sqlite ]; then
      if [ "$BENCH_STATE" != keep ]; then
        rm -f "$data"/refhir.sqlite*
        [ "$BENCH_STATE" = empty ] || cp --reflink=auto "$dir/refhir.sqlite" "$data/refhir.sqlite"
      fi
      flags+=(--sqlite "$data/refhir.sqlite")
    fi # else REFHIR_POSTGRES_URL is in the environment
    # A Postgres database of many tenants. REFHIR_ADMIN_TOKEN is in the environment.
    [ "${BENCH_TENANTS:-0}" = 0 ] || flags+=(--all-tenants)
    [ "$BENCH_ROLE" = server ] || flags+=(--role replica --primary-url "$BENCH_PRIMARY_URL")
    if [ "${BENCH_SMART:-0}" = 1 ]; then # its two secrets are in the environment too
      # SMART needs a login to be configured. The harness never uses it: it signs in as a client of
      # its own. The demo login takes any name, so this server must hold only synthetic data, on a
      # network that only the benchmark's machines can reach (aws.sh makes one).
      flags+=(--smart --smart-demo-login)
      export REFHIR_ALLOW_REMOTE_DEMO_LOGIN=1
    fi
    # Synthetic data on a private network: no signing key passphrase.
    export REFHIR_ALLOW_UNAUTHENTICATED=1 REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY=1 REFHIR_PUBLIC_URL="$BENCH_PRIMARY_URL"
    unset BENCH_CONFIG_B64
    sync # what the copy wrote is not the run's work
    ulimit -n 1048576 2> /dev/null || ulimit -n "$(ulimit -Hn)"
    nohup setsid "$dir/refhir" "${flags[@]}" > "$data/refhir.log" 2>&1 < /dev/null &
    echo $! > "$pidfile"
    ;;
  *) echo "server.sh: start, stop, restart or running" >&2; exit 2 ;;
esac
