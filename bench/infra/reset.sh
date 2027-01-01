#!/usr/bin/env bash
# Puts the machines in the state the next cells need, and writes the targets file. The harness runs
# it on the load machine, as --reset. It reads hosts.env and these variables:
#   BENCH_STATE    empty or prepared
#   BENCH_VARIANT  the name of the server's configuration, or nothing for the default one
#   BENCH_CONFIG   the config file
#   BENCH_SMART    1 to turn SMART on
#   BENCH_TARGETS  the file to write
#   BENCH_SERVER_ENV    more NAME=value lines for the server, such as object store keys
#   BENCH_SECRETS       names of variables to fill with a new random value, such as REFHIR_CLUSTER_SECRET
#   BENCH_TENANT_NAMES  tenants to serve from one Postgres database (--all-tenants)
# It exits with 3 when the server does not start with the config, and prints the end of its log.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. "${BENCH_HOSTS:-$here/hosts.env}"
: "${BENCH_STATE:?}" "${BENCH_TARGETS:?}" "${BENCH_CONFIG:?}"
remote=${BENCH_REMOTE_DIR:-/opt/refhir-bench}

on() { ssh -i "$BENCH_SSH_KEY" -o StrictHostKeyChecking=accept-new "$BENCH_SSH_USER@$1" "${@:2}"; }

replicas=()
if [ "$BENCH_BACKEND" = postgres-replicas ]; then
  for n in $(seq 1 "${BENCH_REPLICAS:-2}"); do
    name=REPLICA${n}_PRIVATE
    replicas+=("${!name}")
  done
fi
secrets=''
for name in $(echo "${BENCH_SECRETS:-}" | tr ',' ' '); do secrets+="$name=$(openssl rand -hex 24)"$'\n'; done
tenants=${BENCH_TENANT_NAMES:-}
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
    if [ -n "$tenants" ]; then
      echo "BENCH_TENANTS=1"
      echo "REFHIR_ADMIN_TOKEN=$BENCH_ADMIN_TOKEN"
    fi
    printf '%s' "$secrets"
    [ -z "${BENCH_SERVER_ENV:-}" ] || printf '%s\n' "$BENCH_SERVER_ENV"
  } | on "$1" "sudo $remote/server.sh start"
}
start "$SERVER_PRIVATE" server
for i in $(seq 1 600); do
  curl --fail --silent --output /dev/null "$primary/readyz" && break
  if [ "$i" = 600 ] || { [ $((i % 10)) = 0 ] && ! on "$SERVER_PRIVATE" "sudo $remote/server.sh running"; }; then
    echo "the server did not start:" >&2
    on "$SERVER_PRIVATE" "sudo tail -n 20 /data/run/refhir.log" >&2
    # A server that ended refused its config. One that is still starting is a failure of the setup.
    on "$SERVER_PRIVATE" "sudo $remote/server.sh running" || exit 3
    exit 1
  fi
  sleep 0.5
done
for host in ${replicas[@]+"${replicas[@]}"}; do start "$host" replica; done
ignored=$(on "$SERVER_PRIVATE" "sudo grep -o 'config section \[[A-Za-z0-9_.]*\] is not one this server reads' /data/run/refhir.log" |
  sed 's/.*\[\(.*\)\].*/"\1"/' | sort -u | paste -sd, - || true)
cluster=$(printf '%s' "$secrets" | sed -n 's/^REFHIR_CLUSTER_SECRET=//p')
tenant_list=''
for name in $(echo "$tenants" | tr ',' ' '); do tenant_list+="${tenant_list:+, }\"$name\""; done

list() { local out=''; for host in "$@"; do out="$out${out:+, }\"http://$host:8080\""; done; echo "[$out]"; }
roles() { # port
  local out="\"server\": \"http://$SERVER_PRIVATE:$1\", \"load\": \"http://$LOAD_PRIVATE:$1\"" n=0
  [ "$BENCH_BACKEND" = sqlite ] || out="$out, \"database\": \"http://$DATABASE_PRIVATE:$1\""
  for host in ${replicas[@]+"${replicas[@]}"}; do n=$((n + 1)); out="$out, \"replica$n\": \"http://$host:$1\""; done
  echo "{$out}"
}
umask 077
cat > "$BENCH_TARGETS" <<JSON
{"backend": "$BENCH_BACKEND", "variant": "${BENCH_VARIANT:-}", "primary": "$primary", "setup": "${BENCH_SETUP:-}",
 "tenants": [$tenant_list], "admin_token": "$([ -n "$tenants" ] && echo "$BENCH_ADMIN_TOKEN" || true)",
 "cluster_secret": "$cluster", "ignored_sections": [$ignored],
 "replicas": $(list ${replicas[@]+"${replicas[@]}"}), "postgres_url": "$url",
 "dcr_token": "$([ "${BENCH_SMART:-0}" = 1 ] && echo "$BENCH_DCR_TOKEN" || true)",
 "hosts": $(roles 9180), "node_exporters": $(roles 9100), "cleartext": true}
JSON
