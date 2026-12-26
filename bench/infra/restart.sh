#!/usr/bin/env bash
# Stops the ReFHIR primary and starts it again on the same database, for the restart cells of
# Suite D. The harness runs it on the load machine, as --restart. It reads hosts.env and:
#   BENCH_RESTART  soft (SIGTERM) or hard (SIGKILL)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. "${BENCH_HOSTS:-$here/hosts.env}"
remote=${BENCH_REMOTE_DIR:-/opt/refhir-bench}
mode=${BENCH_RESTART:-soft}
case "$mode" in soft | hard) ;; *) echo "restart.sh: BENCH_RESTART is soft or hard" >&2; exit 2 ;; esac
ssh -i "$BENCH_SSH_KEY" -o StrictHostKeyChecking=accept-new "$BENCH_SSH_USER@$SERVER_PRIVATE" "sudo $remote/server.sh restart $mode"
