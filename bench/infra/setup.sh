#!/usr/bin/env bash
# Sets up the machines in hosts.env: builds the harness, copies it with ReFHIR and the data set, and
# starts what each role needs. Run it from your own machine. It can run again after a change.
#
#   bench/infra/setup.sh --refhir target/x86_64-unknown-linux-gnu/release/refhir \
#       --refhir-commit abc1234 --packages refhir-packages.bundle --dataset bench/data/sets/S --backend postgres
#
# The refhir binary has to be a Linux build. `docker cp` takes one out of a release image.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bench=$(dirname "$here")
hosts=${BENCH_HOSTS:-$here/hosts.env}
refhir='' commit='' packages='' dataset='' backend=sqlite arch=${ARCH:-amd64}
while [ $# -gt 0 ]; do
  case "$1" in
    --refhir) refhir=$2 ;;
    --refhir-commit) commit=$2 ;;
    --packages) packages=$2 ;;
    --dataset) dataset=$2 ;;
    --backend) backend=$2 ;;
    *) echo "setup.sh: no option $1" >&2; exit 2 ;;
  esac
  shift 2
done
for needed in refhir commit packages dataset; do
  [ -n "${!needed}" ] || { echo "setup.sh: --$needed is needed (--refhir-commit for commit)" >&2; exit 2; }
done
case "$backend" in sqlite | postgres | postgres-replicas) ;; *) echo "no backend $backend" >&2; exit 2 ;; esac
# shellcheck source=/dev/null
. "$hosts"

ssh_to() { ssh -i "$BENCH_SSH_KEY" -o StrictHostKeyChecking=accept-new "$BENCH_SSH_USER@$1" "${@:2}"; }
copy_to() { rsync -az -e "ssh -i $BENCH_SSH_KEY -o StrictHostKeyChecking=accept-new" "${@:2}" "$BENCH_SSH_USER@$1:/opt/refhir-bench/"; }
var() { local name; name=$(echo "$1" | tr '[:lower:]' '[:upper:]')_$2; echo "${!name:-}"; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(cd "$bench" && for tool in rest sync replay data infra/hostd; do
  [ -d "$tool" ] && GOOS=linux GOARCH=$arch CGO_ENABLED=0 go build -o "$work/$(basename "$tool")" "./$tool"
done)

# One set of secrets for every process, made once.
if ! grep -q '^BENCH_DB_PASSWORD=' "$hosts"; then
  for name in BENCH_DB_PASSWORD BENCH_DCR_TOKEN BENCH_SMART_SECRET; do
    echo "$name=$(openssl rand -hex 24)" >> "$hosts"
  done
  # shellcheck source=/dev/null
  . "$hosts"
fi
sed -i.bak '/^BENCH_BACKEND=/d' "$hosts" && rm -f "$hosts.bak"
echo "BENCH_BACKEND=$backend" >> "$hosts"

roles=(server load)
[ "$backend" = sqlite ] || roles+=(database)
if [ "$backend" = postgres-replicas ]; then
  [ "${BENCH_REPLICAS:-0}" -ge 2 ] || { echo "postgres-replicas needs two replica machines" >&2; exit 1; }
  roles+=(replica1 replica2)
fi
for role in "${roles[@]}"; do
  host=$(var "$role" PUBLIC)
  echo "== $role ($host)"
  ssh_to "$host" 'sudo mkdir -p /opt/refhir-bench && sudo chown "$USER" /opt/refhir-bench'
  {
    echo "BENCH_ROLE=$role"
    echo "BENCH_MACHINE_TYPE=$(var "$role" TYPE)"
    echo "BENCH_REGION=$BENCH_REGION"
    echo "BENCH_ZONE=$BENCH_ZONE"
    echo "BENCH_PRICE_PER_HOUR=$(var "$role" PRICE_PER_HOUR)"
    echo "BENCH_REFHIR_COMMIT=$commit"
    echo "BENCH_LISTEN=$(var "$role" PRIVATE)"
  } > "$work/machine.env"
  files=("$work/machine.env" "$work/hostd" "$here/setup-host.sh" "$here/server.sh" "$here/postgres.sh" "$here/postgres.conf")
  case "$role" in
    server | replica*) install -m 755 "$refhir" "$work/refhir"; cp "$packages" "$work/refhir-packages.bundle"; files+=("$work/refhir" "$work/refhir-packages.bundle") ;;
    load) files+=("$work"/rest "$work"/data "$here/reset.sh") ; for t in sync replay; do [ -e "$work/$t" ] && files+=("$work/$t"); done ;;
  esac
  [ "$role" = server ] && [ "$backend" = sqlite ] && files+=("$dataset/refhir.sqlite")
  [ "$role" = database ] && files+=("$dataset/refhir.dump")
  copy_to "$host" "${files[@]}"
  ssh_to "$host" "sudo BENCH_DB_PASSWORD='${BENCH_DB_PASSWORD}' /opt/refhir-bench/setup-host.sh ${role%[0-9]}"
done

# The load machine drives the rest: it needs the addresses, the key and the data set itself.
load=$(var load PUBLIC)
cp "$hosts" "$work/hosts.env"
sed -i.bak 's#^BENCH_SSH_KEY=.*#BENCH_SSH_KEY=/opt/refhir-bench/key.pem#' "$work/hosts.env"
install -m 600 "$BENCH_SSH_KEY" "$work/key.pem"
{
  echo "BENCH_HARNESS_COMMIT=$(git -C "$bench" rev-parse HEAD)"
  [ -z "$(git -C "$bench" status --porcelain -- . ../clients)" ] || echo "BENCH_HARNESS_DIRTY=1"
} >> "$work/hosts.env"
copy_to "$load" "$work/hosts.env" "$work/key.pem"
rsync -az -e "ssh -i $BENCH_SSH_KEY" --exclude refhir.sqlite --exclude refhir.dump "$dataset/" "$BENCH_SSH_USER@$load:/opt/refhir-bench/dataset/"
cat <<TEXT

Ready. On the load machine (ssh -i $BENCH_SSH_KEY $BENCH_SSH_USER@$load):

  cd /opt/refhir-bench && set -a && . ./hosts.env && set +a
  ./rest --targets targets.json --reset ./reset.sh --dataset dataset
TEXT
