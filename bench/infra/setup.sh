#!/usr/bin/env bash
# Sets up the machines in hosts.env: builds the harness, copies it with ReFHIR and the data set, and
# starts what each role needs. Run it from your own machine. It can run again after a change.
#
#   bench/infra/setup.sh --refhir target/x86_64-unknown-linux-gnu/release/refhir \
#       --refhir-commit abc1234 --packages refhir-packages.bundle --dataset bench/data/sets/S --backend postgres
#
# The refhir binary has to be a Linux build. `docker cp` takes one out of a release image.
# --build-dataset S in place of --dataset takes the data set from the research bucket, or builds it
# on the load machine and puts it there (bucket.sh). DRY_RUN=1 prints the commands only.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bench=$(dirname "$here")
hosts=${BENCH_HOSTS:-$here/hosts.env}
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
refhir='' commit='' packages='' dataset='' scale='' backend=sqlite arch=${ARCH:-amd64}
while [ $# -gt 0 ]; do
  case "$1" in
    --refhir) refhir=$2 ;;
    --refhir-commit) commit=$2 ;;
    --packages) packages=$2 ;;
    --dataset) dataset=$2 ;;
    --build-dataset) scale=$2 ;;
    --backend) backend=$2 ;;
    *) echo "setup.sh: no option $1" >&2; exit 2 ;;
  esac
  shift 2
done
for needed in refhir commit packages; do
  [ -n "${!needed}" ] || { echo "setup.sh: --$needed is needed (--refhir-commit for commit)" >&2; exit 2; }
done
if { [ -n "$dataset" ] && [ -n "$scale" ]; } || { [ -z "$dataset" ] && [ -z "$scale" ]; }; then
  echo "setup.sh: give --dataset or --build-dataset" >&2
  exit 2
fi
case "$backend" in sqlite | postgres | postgres-replicas) ;; *) echo "no backend $backend" >&2; exit 2 ;; esac
case "$scale" in '' | XS | S | M1 | M | L) ;; *) echo "no scale $scale" >&2; exit 2 ;; esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if [ "$DRY_RUN" = 1 ]; then cp "$hosts" "$work/hosts.dry"; hosts=$work/hosts.dry; fi
# shellcheck source=/dev/null
. "$hosts"
if [ -n "$scale" ] && [ -z "${BENCH_BUCKET:-}" ]; then
  echo "setup.sh: --build-dataset needs BENCH_BUCKET in $hosts (bucket.sh create, then aws.sh up)" >&2
  exit 2
fi

remote=/opt/refhir-bench
ssh_to() { run ssh -i "$BENCH_SSH_KEY" -o StrictHostKeyChecking=accept-new -o ServerAliveInterval=60 "$BENCH_SSH_USER@$1" "${@:2}"; }
copy_to() { run rsync -az -e "ssh -i $BENCH_SSH_KEY -o StrictHostKeyChecking=accept-new" "${@:2}" "$BENCH_SSH_USER@$1:$remote/"; }
var() { local name; name=$(echo "$1" | tr '[:lower:]' '[:upper:]')_$2; echo "${!name:-}"; }

(cd "$bench" && for tool in rest sync replay feed data infra/hostd; do
  if [ "$DRY_RUN" = 1 ]; then touch "$work/$(basename "$tool")"; continue; fi
  [ -d "$tool" ] && GOOS=linux GOARCH=$arch CGO_ENABLED=0 go build -o "$work/$(basename "$tool")" "./$tool"
done)
install -m 755 "$refhir" "$work/refhir"
cp "$packages" "$work/refhir-packages.bundle"

# One set of secrets for every process, made once.
if ! grep -q '^BENCH_DB_PASSWORD=' "$hosts"; then
  for name in BENCH_DB_PASSWORD BENCH_DCR_TOKEN BENCH_SMART_SECRET BENCH_ADMIN_TOKEN; do
    echo "$name=$(openssl rand -hex 24)" >> "$hosts"
  done
  # shellcheck source=/dev/null
  . "$hosts"
fi
sed -i.bak '/^BENCH_BACKEND=/d' "$hosts" && rm -f "$hosts.bak"
echo "BENCH_BACKEND=$backend" >> "$hosts"

grep -q '^BENCH_ADMIN_TOKEN=' "$hosts" || echo "BENCH_ADMIN_TOKEN=$(openssl rand -hex 24)" >> "$hosts"

# A data set from the bucket is made on the load machine first. The m1-build setup has only the
# load machine: it builds the data set and stores it in the bucket.
roles=(server load) prepared=''
[ -z "$scale" ] || roles=(load server)
if [ -z "${SERVER_PUBLIC:-}" ]; then
  [ -n "$scale" ] || { echo "setup.sh: $hosts has no server machine, so give --build-dataset" >&2; exit 2; }
  roles=(load)
fi
[ "$backend" = sqlite ] || [ -z "${SERVER_PUBLIC:-}" ] || roles+=(database)
if [ "$backend" = postgres-replicas ]; then
  [ "${BENCH_REPLICAS:-0}" -ge 1 ] || { echo "postgres-replicas needs a replica machine (REPLICAS=1 or SETUP=medium-two)" >&2; exit 1; }
  for n in $(seq 1 "$BENCH_REPLICAS"); do roles+=("replica$n"); done
fi
for role in "${roles[@]}"; do
  host=$(var "$role" PUBLIC)
  echo "== $role ($host)"
  ssh_to "$host" "sudo mkdir -p $remote && sudo chown \"\$USER\" $remote"
  {
    echo "BENCH_ROLE=$role"
    echo "BENCH_MACHINE_TYPE=$(var "$role" TYPE)"
    echo "BENCH_REGION=$BENCH_REGION"
    echo "BENCH_ZONE=$BENCH_ZONE"
    echo "BENCH_PRICE_PER_HOUR=$(var "$role" PRICE_PER_HOUR)"
    echo "BENCH_PRICE_SOURCE=$(var "$role" PRICE_SOURCE)"
    echo "BENCH_PRICE_DATE=$(var "$role" PRICE_DATE)"
    echo "BENCH_REFHIR_COMMIT=$commit"
    echo "BENCH_LISTEN=$(var "$role" PRIVATE)"
    echo "BENCH_BUCKET=${BENCH_BUCKET:-}"
    echo "BENCH_BUCKET_REGION=${BENCH_BUCKET_REGION:-us-east-1}"
    echo "BENCH_SETUP=${BENCH_SETUP:-}"
    echo "AWS_DEFAULT_REGION=$BENCH_REGION"
  } > "$work/machine.env"
  files=("$work/machine.env" "$work/hostd" "$here/setup-host.sh" "$here/server.sh" "$here/postgres.sh" "$here/postgres.conf" "$here/lib.sh" "$here/s3.sh" "$here/detach.sh")
  case "$role" in
    server | replica*) files+=("$work/refhir" "$work/refhir-packages.bundle") ;;
    load)
      files+=("$work"/rest "$work"/data "$here/reset.sh" "$here/restart.sh" "$here/garage.sh") ; for t in sync replay feed; do [ -e "$work/$t" ] && files+=("$work/$t"); done
      [ -z "$scale" ] || files+=("$work/refhir" "$work/refhir-packages.bundle" "$bench/data/build.sh" "$bench/data/synthea.properties")
      ;;
  esac
  if [ -z "$scale" ]; then
    if [ "$role" = server ] && [ "$backend" = sqlite ]; then files+=("$dataset/refhir.sqlite"); fi
    if [ "$role" = database ]; then files+=("$dataset/refhir.dump"); fi
  fi
  copy_to "$host" "${files[@]}"
  if [ -n "$scale" ]; then # postgres.sh restores the dump when setup-host.sh installs it
    if [ "$role" = server ] && [ "$backend" = sqlite ]; then ssh_to "$host" "sudo $remote/s3.sh fetch '$prepared' refhir.sqlite"; fi
    if [ "$role" = database ]; then ssh_to "$host" "sudo $remote/s3.sh fetch '$prepared' refhir.dump"; fi
  fi
  ssh_to "$host" "sudo BENCH_DB_PASSWORD='${BENCH_DB_PASSWORD}' $remote/setup-host.sh ${role%[0-9]}"
  if [ "$role" = load ] && [ -n "$scale" ]; then
    # A Postgres run uses no SQLite database, so none is prepared.
    prepare=postgres
    [ "$backend" != sqlite ] || prepare=sqlite
    ssh_to "$host" "sudo $remote/detach.sh dataset $remote/s3.sh dataset $scale --backends $prepare"
    prepared=$(ssh_to "$host" cat "$remote/prepared.key")
    [ "$DRY_RUN" != 1 ] || prepared=bench/datasets/prepared/$scale/'<version>-<commit>/<packages-sha256>'
    case "$prepared" in bench/datasets/prepared/*) ;; *) echo "setup.sh: the load machine has no prepared key" >&2; exit 1 ;; esac
  fi
done

# The load machine drives the rest: it needs the addresses, the key and the data set itself.
load=$(var load PUBLIC)
cp "$hosts" "$work/hosts.env"
sed -i.bak "s#^BENCH_SSH_KEY=.*#BENCH_SSH_KEY=$remote/key.pem#" "$work/hosts.env"
install -m 600 "$BENCH_SSH_KEY" "$work/key.pem"
{
  echo "BENCH_HARNESS_COMMIT=$(git -C "$bench" rev-parse HEAD)"
  [ -z "$(git -C "$bench" status --porcelain -- . ../clients)" ] || echo "BENCH_HARNESS_DIRTY=1"
} >> "$work/hosts.env"
copy_to "$load" "$work/hosts.env" "$work/key.pem"
if [ -z "$scale" ]; then
  run rsync -az -e "ssh -i $BENCH_SSH_KEY" --exclude refhir.sqlite --exclude refhir.dump "$dataset/" "$BENCH_SSH_USER@$load:$remote/dataset/"
fi
cat <<TEXT

Ready. On the load machine (ssh -i $BENCH_SSH_KEY $BENCH_SSH_USER@$load):

  cd $remote && set -a && . ./hosts.env && set +a
  ./rest --targets targets.json --reset ./reset.sh --dataset dataset

A run that takes hours keeps going after the ssh connection stops when it runs as a unit:

  systemd-run --user --unit=suite-a --working-directory=$remote \\
    bash -c 'set -a && . ./hosts.env && set +a && exec ./rest --targets targets.json --reset ./reset.sh --dataset dataset > suite-a.log 2>&1'

For the sub-suites of Suite D, see bench/SUITE-D.md. They also take --restart ./restart.sh.
TEXT
if [ -n "${BENCH_BUCKET:-}" ]; then
  echo "  ./s3.sh results results/<folder>    # to s3://$BENCH_BUCKET/bench/results/<folder>/"
fi
