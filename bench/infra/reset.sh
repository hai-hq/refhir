#!/usr/bin/env bash
# Puts the machines in the state the next cells need, and writes the targets file. The harness runs
# it on the load machine, as --reset. It reads hosts.env and these variables:
#   BENCH_STATE    empty or prepared
#   BENCH_VARIANT  the name of the server's configuration, or nothing for the default one
#   BENCH_CONFIG   the config file
#   BENCH_SMART    1 to turn SMART on
#   BENCH_TARGETS  the file to write
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. "${BENCH_HOSTS:-$here/hosts.env}"
: "${BENCH_STATE:?}" "${BENCH_TARGETS:?}" "${BENCH_CONFIG:?}"
remote=${BENCH_REMOTE_DIR:-/opt/refhir-bench}

on() { ssh -i "$BENCH_SSH_KEY" -o StrictHostKeyChecking=accept-new "$BENCH_SSH_USER@$1" "${@:2}"; }

replicas=()
if [ "$BENCH_BACKEND" = postgres-replicas ]; then replicas=("$REPLICA1_PRIVATE" "$REPLICA2_PRIVATE"); fi
primary=http://$SERVER_PRIVATE:8080
url=''
for host in "$SERVER_PRIVATE" ${replicas[@]+"${replicas[@]}"}; do on "$host" "sudo $remote/server.sh stop"; done
if [ "$BENCH_BACKEND" != sqlite ]; then
  on "$DATABASE_PRIVATE" "sudo $remote/postgres.sh reset $BENCH_STATE"
  url="postgres://refhir:$BENCH_DB_PASSWORD@$DATABASE_PRIVATE:5432/refhir"
fi

start() { # host, role
  {
    echo "BENCH_ROLE=$2"
    echo "BENCH_BACKEND=$BENCH_BACKEND"
    echo "BENCH_STATE=$BENCH_STATE"
    echo "BENCH_SMART=${BENCH_SMART:-0}"
    echo "BENCH_PRIMARY_URL=$primary"
    echo "BENCH_CONFIG_B64=$(printf %s "$BENCH_CONFIG" | base64 | tr -d '\n')"
    [ -z "$url" ] || echo "REFHIR_POSTGRES_URL=$url"
    if [ "${BENCH_SMART:-0}" = 1 ]; then
      echo "REFHIR_SMART_DCR_TOKEN=$BENCH_DCR_TOKEN"
      echo "REFHIR_SMART_CONFIDENTIAL_SECRET=$BENCH_SMART_SECRET"
    fi
  } | on "$1" "sudo $remote/server.sh start"
}
start "$SERVER_PRIVATE" server
for i in $(seq 1 600); do
  curl --fail --silent --output /dev/null "$primary/readyz" && break
  if [ "$i" = 600 ] || { [ $((i % 10)) = 0 ] && ! on "$SERVER_PRIVATE" "sudo $remote/server.sh running"; }; then
    echo "the server did not start:" >&2
    on "$SERVER_PRIVATE" "sudo tail -n 20 /data/run/refhir.log" >&2
    exit 1
  fi
  sleep 0.5
done
for host in ${replicas[@]+"${replicas[@]}"}; do start "$host" replica; done

list() { local out=''; for host in "$@"; do out="$out${out:+, }\"http://$host:8080\""; done; echo "[$out]"; }
roles() { # port
  local out="\"server\": \"http://$SERVER_PRIVATE:$1\", \"load\": \"http://$LOAD_PRIVATE:$1\"" n=0
  [ "$BENCH_BACKEND" = sqlite ] || out="$out, \"database\": \"http://$DATABASE_PRIVATE:$1\""
  for host in ${replicas[@]+"${replicas[@]}"}; do n=$((n + 1)); out="$out, \"replica$n\": \"http://$host:$1\""; done
  echo "{$out}"
}
umask 077
cat > "$BENCH_TARGETS" <<JSON
{"backend": "$BENCH_BACKEND", "variant": "${BENCH_VARIANT:-}", "primary": "$primary",
 "replicas": $(list ${replicas[@]+"${replicas[@]}"}), "postgres_url": "$url",
 "dcr_token": "$([ "${BENCH_SMART:-0}" = 1 ] && echo "$BENCH_DCR_TOKEN" || true)",
 "hosts": $(roles 9180), "node_exporters": $(roles 9100)}
JSON
