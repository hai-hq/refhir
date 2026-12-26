#!/usr/bin/env bash
# Builds a benchmark data set: Synthea output, a manifest, and a prepared database for each backend.
#
#   bench/data/build.sh S                 1,000 patients
#   bench/data/build.sh M --jobs 16       100,000 patients
#   bench/data/build.sh M1 --jobs 16      100,000 patients with one year of history, in 8 tenants
#   bench/data/build.sh XS --no-prepare   10 patients, for development
#   bench/data/build.sh S --settings      prints the settings.json of a build, and builds nothing
#
# The same script gives the same data on every machine: Synthea's version and checksum, the seeds,
# the dates and the time zone are all fixed. The population is made in shards, each with a seed of
# its own, so that a large set can use many cores. The number of shards is part of the scale:
# --jobs changes how many run at once, and not the data.
#
# Needs Java 17 or later and Go. Preparing the databases also needs the ReFHIR release binary
# (`cargo build --release -p refhir`), and Docker for Postgres. BENCH_SET_DIR replaces the output
# folder, and BENCH_DATA_TOOL names a built `data` program to use in place of `go run ./data`.
set -euo pipefail

SYNTHEA_VERSION=4.0.0
SYNTHEA_SHA256=ed43c20ad40ba5c3bc724503a5af032715fe3c491620b766148e7c2361e6ecc1
SYNTHEA_URL="https://github.com/synthetichealth/synthea/releases/download/v$SYNTHEA_VERSION/synthea-with-dependencies.jar"
SEED=135
REFERENCE_DATE=20250101
LOCATION=Massachusetts

here=$(cd "$(dirname "$0")" && pwd)
scale=${1:-}
years=''
case "$scale" in
  XS) shards=1 each=10 ;;
  S) shards=4 each=250 ;;
  M1) shards=100 each=1000 years=1 ;;
  M) shards=100 each=1000 ;;
  L) shards=1000 each=1000 ;;
  *) sed -n '2,10p' "$0" | cut -c3- >&2; exit 2 ;;
esac
shift
settings() {
  cat <<JSON
{"scale": "$scale", "synthea": "$SYNTHEA_VERSION", "jar_sha256": "$SYNTHEA_SHA256", "seed": $SEED,
 "shards": $shards, "patients_asked": $((shards * each)), "reference_date": "$REFERENCE_DATE",
 "location": "$LOCATION"${years:+, \"years_of_history\": $years}}
JSON
}

# tenants: how a scale is split into the tenants of one Postgres database, by shard. M1 has three
# large tenants of 30 shards and five small ones of 2 shards (bench/SUITE-D.md).
tenants() {
  [ "$scale" = M1 ] || return 0
  local first=0 name size n out=''
  for name in t1:30 t2:30 t3:30 s1:2 s2:2 s3:2 s4:2 s5:2; do
    size=${name#*:} name=${name%%:*} n=''
    for i in $(seq "$first" $((first + size - 1))); do n+="${n:+, }\"$(printf 'shard-%04d' "$i")\""; done
    out+="${out:+,
  }{\"name\": \"$name\", \"shards\": [$n]}"
    first=$((first + size))
  done
  printf '{"tenants": [\n  %s\n]}\n' "$out"
}
jobs=4 prepare=1 backends=sqlite,postgres
extra=()
while [ $# -gt 0 ]; do
  case "$1" in
    --jobs) jobs=$2; shift 2 ;;
    --no-prepare) prepare=0; shift ;;
    --backends) backends=$2; shift 2 ;;
    --settings) settings; exit 0 ;;
    --) shift; extra=("$@"); break ;;
    *) echo "build.sh: no option $1" >&2; exit 2 ;;
  esac
done

out=${BENCH_SET_DIR:-$here/sets/$scale}
tool=(go run ./data)
[ -z "${BENCH_DATA_TOOL:-}" ] || tool=("$BENCH_DATA_TOOL")
if [ -e "$out/manifest.json" ]; then
  echo "$out is already built. Remove it to build it again." >&2
  exit 1
fi

# The jar is 190 MB, so it is kept. SYNTHEA_JAR names one that is already on the machine.
jar=${SYNTHEA_JAR:-$here/cache/synthea-$SYNTHEA_VERSION.jar}
if [ ! -f "$jar" ]; then
  mkdir -p "$(dirname "$jar")"
  echo "downloading Synthea $SYNTHEA_VERSION"
  curl --fail --location --silent --show-error --output "$jar.part" "$SYNTHEA_URL"
  mv "$jar.part" "$jar"
fi
sum=$({ sha256sum "$jar" 2>/dev/null || shasum -a 256 "$jar"; } | cut -d' ' -f1)
if [ "$sum" != "$SYNTHEA_SHA256" ]; then
  echo "$jar has the SHA-256 $sum, and Synthea $SYNTHEA_VERSION has $SYNTHEA_SHA256" >&2
  exit 1
fi

shard() {
  local n=$1 dir
  dir=$(printf '%s/shard-%04d' "$out" "$n")
  [ -e "$dir/done" ] && return # a build that was stopped goes on where it was
  rm -rf "$dir"
  mkdir -p "$dir"
  # The clinicians have one seed in every shard, so that the shards share one set of them.
  (cd "$dir" && java -Duser.timezone=UTC -jar "$jar" -c "$here/synthea.properties" \
    -s $((SEED + n)) -cs $SEED -r $REFERENCE_DATE -e $REFERENCE_DATE -p "$each" \
    --exporter.baseDirectory="$dir" ${years:+--exporter.years_of_history="$years"} "$LOCATION" > "$dir/synthea.log" 2>&1) \
    || { echo "Synthea failed: $dir/synthea.log" >&2; return 1; }
  touch "$dir/done"
}
export -f shard
export out jar here SEED REFERENCE_DATE LOCATION each years

mkdir -p "$out"
echo "making $((shards * each)) patients in $shards shards, $jobs at once"
seq 0 $((shards - 1)) | xargs -P "$jobs" -I{} bash -c 'set -euo pipefail; shard {}'

settings > "$out/settings.json"
tenants > "$out/tenants.json"
[ -s "$out/tenants.json" ] || rm "$out/tenants.json"
cd "$here/.."
"${tool[@]}" manifest --dir "$out"
if [ "$prepare" = 1 ]; then
  "${tool[@]}" prepare --dir "$out" --backends "$backends" ${extra[@]+"${extra[@]}"}
fi
