#!/usr/bin/env bash
# Times tenant creation on an --all-tenants host, with and without directory packages.
#
#   PKG_A=/path/to/package PKG_B=/path/to/large-terminology-package scripts/perf-tenant-packages.sh
#
# Needs: Docker, curl, and bc. Starts Postgres and a ReFHIR host (REFHIR_IMAGE, default
# ghcr.io/hai-hq/refhir:0.1.2) on a Docker network of its own, and removes them at the end.
# Uses host ports 18180, 18181, and 15433. Writes a summary and each host log to $PERF_OUT.
#
# To time a local build, set REFHIR_BIN to the binary and REFHIR_PACKAGE_BUNDLE to a prepared
# packages file. The host then runs on this machine, and Postgres stays in Docker.
#
# Scenarios: no packages; tenants list PKG_A; tenants list PKG_A and PKG_B; the host is given both
# with --package and tenants list none. Each makes N tenants (default 4). With PKG_B, it also times
# CodeSystem $validate-code, $lookup, and $subsumes for ICD10_URL and ICD11_URL.
set -u
: "${PKG_A:?set PKG_A to a package directory}"
: "${PKG_B:?set PKG_B to a package directory}"
OUT=${PERF_OUT:-$(mktemp -d)}
IMG=${REFHIR_IMAGE:-ghcr.io/hai-hq/refhir:0.1.2}
N=${N:-4}
ICD10_URL=${ICD10_URL:-http://hl7.org/fhir/sid/icd-10}
ICD10_CODE=${ICD10_CODE:-A01.0}
ICD10_PARENT=${ICD10_PARENT:-A00-A09}
ICD11_URL=${ICD11_URL:-http://id.who.int/icd/release/11/mms}
ICD11_CODE=${ICD11_CODE:-1A00}
NET=refhir-perf-net
PG=refhir-perf-pg
RF=refhir-perf-host
TOKEN=perf-admin-token-0123456789
BIN=${REFHIR_BIN:-}
if [ -n "$BIN" ]; then
  : "${REFHIR_PACKAGE_BUNDLE:?set REFHIR_PACKAGE_BUNDLE with REFHIR_BIN}"
  A=$PKG_A
  B=$PKG_B
else
  A=/packages/a
  B=/packages/b
fi
RF_PID=
mkdir -p "$OUT"

stop_host() {
  if [ -n "$BIN" ]; then
    [ -n "$RF_PID" ] && kill "$RF_PID" 2>/dev/null && wait "$RF_PID" 2>/dev/null
    RF_PID=
  else
    docker rm -f "$RF" >/dev/null 2>&1
  fi
}

cleanup() {
  stop_host
  docker rm -f "$PG" >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
}
trap cleanup EXIT
cleanup
docker network create "$NET" >/dev/null
docker run -d --name "$PG" --network "$NET" -p 127.0.0.1:15433:5432 -e POSTGRES_USER=admin -e POSTGRES_PASSWORD=pw \
  -e POSTGRES_DB=postgres postgres:18-alpine >/dev/null
for _ in $(seq 1 60); do
  docker exec "$PG" pg_isready -U admin -h 127.0.0.1 >/dev/null 2>&1 && break
  sleep 1
done
sleep 2
# Row-level security does not bind a superuser, so the host connects as an ordinary role.
docker exec "$PG" psql -U admin -d postgres -c "CREATE ROLE refhir LOGIN PASSWORD 'pw'" >/dev/null

now() { date +%s.%N; }
since() { echo "$(now) - $1" | bc; }
say() { echo "$*" | tee -a "$OUT/summary.txt"; }
mem() {
  if [ -n "$BIN" ]; then
    echo "$(($(ps -o rss= -p "$RF_PID") / 1024))MiB"
  else
    docker stats --no-stream --format '{{.MemUsage}}' "$RF"
  fi
}
host_log() {
  if [ -n "$BIN" ]; then cat "$OUT/host.log"; else docker logs "$RF" 2>&1; fi
}

timed_get() { # label, path under the tenant
  local started body
  started=$(now)
  body=$(curl -s "http://127.0.0.1:18180/t/$2")
  say "   $1: $(since "$started")s $(echo "$body" | head -c 120)"
}

scenario() { # name, then extra host arguments; tenant packages in $TPK
  local name=$1
  shift
  stop_host
  docker exec "$PG" psql -U admin -d postgres -c "DROP DATABASE IF EXISTS perf WITH (FORCE)" >/dev/null
  docker exec "$PG" psql -U admin -d postgres -c "CREATE DATABASE perf OWNER refhir" >/dev/null
  if [ -n "$BIN" ]; then
    (cd "$OUT" && exec env REFHIR_ADMIN_TOKEN=$TOKEN REFHIR_PACKAGE_BUNDLE="$REFHIR_PACKAGE_BUNDLE" \
      "$BIN" --postgres "postgres://refhir:pw@127.0.0.1:15433/perf" --all-tenants \
      --bind 127.0.0.1:18180 --admin-bind 127.0.0.1:18181 --public-url http://127.0.0.1:18180 \
      --update-as-create "$@" >"$OUT/host.log" 2>&1) &
    RF_PID=$!
  else
    docker run -d --name "$RF" --network "$NET" -p 127.0.0.1:18180:8080 -p 127.0.0.1:18181:8081 \
      -e REFHIR_ADMIN_TOKEN=$TOKEN -e REFHIR_ALLOW_UNAUTHENTICATED=1 \
      -e REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY=1 -v "$PKG_A":/packages/a:ro -v "$PKG_B":/packages/b:ro "$IMG" \
      --postgres "postgres://refhir:pw@$PG:5432/perf" --all-tenants --bind 0.0.0.0:8080 \
      --admin-bind 0.0.0.0:8081 --public-url http://127.0.0.1:18180 --update-as-create "$@" >/dev/null
  fi
  local started
  started=$(now)
  for _ in $(seq 1 600); do
    host_log | grep -q "ready to make tenants" && break
    sleep 0.5
  done
  say "== $name: warm-up done in $(since "$started")s; tenant packages $TPK; host memory $(mem)"
  for i in $(seq 1 "$N"); do
    started=$(now)
    local code
    code=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18181/admin/tenants \
      -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
      -d "{\"name\":\"t$i\",\"packages\":$TPK,\"update_as_create\":true,\"smart\":false}")
    for _ in $(seq 1 600); do
      [ "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18180/t/t$i/metadata")" = 200 ] && break
      sleep 0.1
    done
    say "   t$i: POST $code, serves after $(since "$started")s, host memory $(mem)"
  done
  if [ "$name" = a-and-b ] || [ "$name" = host-package ]; then
    local validate="CodeSystem/\$validate-code?url=$ICD10_URL&code=$ICD10_CODE&abstract=false"
    local lookup="CodeSystem/\$lookup?system=$ICD11_URL&code=$ICD11_CODE"
    local subsumes="CodeSystem/\$subsumes?system=$ICD10_URL&codeA=$ICD10_PARENT&codeB=$ICD10_CODE"
    for step in 1 2; do timed_get "ICD-10 validate-code $step" "t1/$validate"; done
    for step in 1 2; do timed_get "ICD-11 lookup $step" "t1/$lookup"; done
    timed_get "ICD-10 validate-code after ICD-11" "t1/$validate"
    timed_get "ICD-10 subsumes" "t1/$subsumes"
    timed_get "ICD-10 validate-code on t$N" "t$N/$validate"
  fi
  host_log >"$OUT/$name.log"
}

: >"$OUT/summary.txt"
TPK='[]' scenario none
TPK="[\"$A\"]" scenario a
TPK="[\"$A\",\"$B\"]" scenario a-and-b
TPK='[]' scenario host-package --package "$A" --package "$B"
echo "results in $OUT"
