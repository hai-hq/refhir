#!/usr/bin/env bash
# Moves data sets and results between a benchmark machine and the research bucket (bucket.sh).
# setup.sh copies it to the machines. It reads BENCH_BUCKET from machine.env.
#
#   s3.sh dataset S                   load machine, as root: gets or builds the data set
#   s3.sh dataset S --put-manifest    the same, and puts manifests it writes again in the bucket
#   s3.sh dataset S --backends postgres  prepares only these databases (default sqlite,postgres)
#   s3.sh fetch KEY refhir.sqlite     server or database machine: one prepared database
#   s3.sh results results/<folder>    copies a results folder to the bucket
#
# Each download is checked against the SHA256SUMS of its key. A key without SHA256SUMS is not
# complete, so the upload writes that file last. DRY_RUN=1 prints the commands only.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
dir=${BENCH_DIR:-$here}
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
# shellcheck source=/dev/null
[ ! -e "$dir/machine.env" ] || . "$dir/machine.env"
: "${BENCH_BUCKET:?no research bucket: run bench/infra/bucket.sh create, then aws.sh up}"
# The bucket may be in another region than the machines.
export AWS_DEFAULT_REGION=${BENCH_BUCKET_REGION:-${AWS_DEFAULT_REGION:-${BENCH_REGION:-us-east-1}}} AWS_PAGER=""
s3=s3://$BENCH_BUCKET
build=$dir/build.sh
[ -e "$build" ] || build=$here/../data/build.sh
# The files of a prepared key. The Synthea key holds every other file of the data set.
prepared_files=(refhir.sqlite refhir.sqlite.packages refhir.dump refhir.dump.packages load-sqlite.json load-postgres.json manifest.sha256)
# Files of the load machine only.
local_files=(prepared.key prepared.sha256 refhir.sqlite.unchecked refhir.dump.unchecked)

die() { echo "s3.sh: $*" >&2; exit 1; }

database_of() { # backend
  case "$1" in
    sqlite) echo refhir.sqlite ;;
    postgres) echo refhir.dump ;;
    *) die "no backend $1: give sqlite or postgres" ;;
  esac
}

same_settings() { # file, JSON
  [ "$(jq -S . "$1")" = "$(jq -S . <<< "$2")" ]
}

need_aws() {
  command -v aws > /dev/null && return
  run snap install aws-cli --classic > /dev/null
  export PATH=$PATH:/snap/bin
}

complete() { # key
  local found=None
  [ "${DRY_RUN_FOUND:-0}" = 1 ] && found=$1/SHA256SUMS
  [ "$(run_out "$found" aws s3api list-objects-v2 --bucket "$BENCH_BUCKET" --prefix "$1/SHA256SUMS" \
    --max-items 1 --query 'Contents[0].Key' --output text)" = "$1/SHA256SUMS" ]
}

sums() { # folder, file to write, names to leave out...
  local folder=$1 out=$2 leave=()
  shift 2
  for name in "$out" "$out.part" "$@"; do leave+=(! -name "$name"); done
  if [ "$DRY_RUN" = 1 ]; then shown sha256sum "<every file of $folder>" ">" "$folder/$out"; return; fi
  (cd "$folder" && find . -type f "${leave[@]}" -printf '%P\0' | sort -z | xargs -0 sha256sum) > "$folder/$out.part"
  mv "$folder/$out.part" "$folder/$out"
}

check() { # folder, sums file, names to leave out...
  local folder=$1 file=$2 skip='' name
  shift 2
  for name in "$@"; do skip+="${skip:+|}${name//./\\.}"; done
  if [ "$DRY_RUN" = 1 ]; then shown sha256sum --check --quiet --strict "$folder/$file"; return; fi
  (cd "$folder" && grep -Ev "^[0-9a-f]{64}  ($skip)\$" "$file" | sha256sum --check --quiet --strict) ||
    die "$folder does not match $file"
}

# describe FOLDER: writes the manifests again when they are missing or from an older harness, whose
# expected counts can be wrong. Sets described=1 when it wrote one, and same_counts to the checksum of
# the old manifest.json when the new one differs from it in its version only.
describe() {
  local folder=$1 stale old='' sum=''
  stale=$(run_out manifest.json "$dir/data" stale --dir "$folder")
  if grep -qx manifest.json <<< "$stale"; then
    echo "$folder/manifest.json is missing or from an older harness: describing the data set again"
    if [ "$DRY_RUN" != 1 ] && [ -e "$folder/manifest.json" ]; then
      old=$(jq -S 'del(.version)' "$folder/manifest.json")
      sum=$(sha256sum "$folder/manifest.json" | cut -d' ' -f1)
    fi
    run "$dir/data" manifest --dir "$folder"
    if [ -n "$old" ] && [ "$(jq -S 'del(.version)' "$folder/manifest.json")" = "$old" ]; then same_counts=$sum; fi
    described=1
  elif grep -qx manifest-d.json <<< "$stale"; then
    run "$dir/data" manifest-d --dir "$folder"
    described=1
  fi
}

put_synthea() { # folder, key
  local leave=() name
  for name in SHA256SUMS "${local_files[@]}" "${prepared_files[@]}"; do leave+=(--exclude "$name"); done
  run aws s3 sync "$1/" "$s3/$2/" --only-show-errors "${leave[@]}"
  run aws s3 cp "$1/SHA256SUMS" "$s3/$2/SHA256SUMS" --only-show-errors
}

dataset() {
  local scale=$1 put=$2 backends
  IFS=, read -r -a backends <<< "$3"
  local set=$dir/dataset settings synthea version packages manifest prepared name described=0 same_counts=
  run apt-get install -y -q openjdk-17-jre-headless docker.io jq > /dev/null
  run systemctl enable --now docker
  need_aws
  settings=$("$build" "$scale" --settings)
  # A set of another scale or seed from an earlier setup is not reused.
  if [ "$DRY_RUN" != 1 ] && [ -e "$set/settings.json" ] && ! same_settings "$set/settings.json" "$settings"; then
    echo "$set holds another data set: removing it"
    rm -rf "$set"
  fi
  run mkdir -p "$set"
  synthea=bench/datasets/synthea/$scale/$(jq -r '.synthea + "-seed-" + (.seed | tostring)' <<< "$settings")
  if complete "$synthea"; then
    echo "Synthea data from $s3/$synthea"
    # A file that an earlier describe wrote again has another time, so it comes from the bucket again.
    run aws s3 sync "$s3/$synthea/" "$set/" --only-show-errors --exact-timestamps
    check "$set" SHA256SUMS
    describe "$set"
    if [ "$described" = 1 ]; then
      sums "$set" SHA256SUMS "${local_files[@]}" "${prepared_files[@]}"
      if [ "$put" = --put-manifest ]; then
        # Without SHA256SUMS the key is not complete while the new files go up.
        run aws s3 rm "$s3/$synthea/SHA256SUMS" --only-show-errors
        put_synthea "$set" "$synthea"
        echo "new manifests in $s3/$synthea"
      else
        echo "$s3/$synthea keeps its manifests: give --put-manifest to replace them"
      fi
    fi
  else
    if [ ! -e "$set/manifest.json" ]; then
      run env BENCH_SET_DIR="$set" BENCH_DATA_TOOL="$dir/data" "$build" "$scale" --no-prepare --jobs "$(nproc)"
    fi
    [ "$DRY_RUN" = 1 ] || same_settings "$set/settings.json" "$settings" || die "$set was not made with the settings of $build $scale"
    describe "$set"
    sums "$set" SHA256SUMS "${local_files[@]}" "${prepared_files[@]}"
    put_synthea "$set" "$synthea"
    echo "Synthea data in $s3/$synthea"
  fi
  [ "$DRY_RUN" = 1 ] || same_settings "$set/settings.json" "$settings" || die "$s3/$synthea was made with other settings than $build"

  version=$(run_out 'refhir 0.2.1' "$dir/refhir" --version | awk '{print $NF}')
  [[ $version =~ ^[0-9A-Za-z.+-]+$ ]] || die "no version from $dir/refhir --version"
  packages=$(run_out '<packages-sha256>' sha256sum "$dir/refhir-packages.bundle" | cut -d' ' -f1)
  manifest=$(run_out '<manifest-sha256>' sha256sum "$set/manifest.json" | cut -d' ' -f1)
  # A release number holds many commits, and a commit can change the index rows.
  [ -z "${BENCH_REFHIR_COMMIT:-}" ] || version=$version-${BENCH_REFHIR_COMMIT:0:12}
  prepared=bench/datasets/prepared/$scale/$version/$packages
  # Prepare files of another build or other packages are not reused. Files with no key are from
  # an older harness, so they go too.
  if [ "$DRY_RUN" != 1 ] && [ "$(cat "$set/prepared.key" 2> /dev/null)" != "$prepared" ]; then
    for name in "${prepared_files[@]}" "${local_files[@]}"; do
      if [ -e "$set/$name" ]; then
        echo "$set holds the prepare files of $(cat "$set/prepared.key" 2> /dev/null || echo 'an unknown key'): removing them"
        break
      fi
    done
    (cd "$set" && rm -f "${prepared_files[@]}" "${local_files[@]}")
    echo "$prepared" > "$set/prepared.key"
  fi
  local backend file missing=() made=(manifest.sha256)
  if complete "$prepared"; then
    echo "prepared databases from $s3/$prepared"
    run aws s3 cp "$s3/$prepared/SHA256SUMS" "$set/prepared.sha256" --only-show-errors
    for backend in "${backends[@]}"; do
      [ "$DRY_RUN" = 1 ] || grep -q "  $(database_of "$backend")\$" "$set/prepared.sha256" || missing+=("$backend")
    done
    # The server and the database machine take the databases from the bucket themselves.
    run aws s3 sync "$s3/$prepared/" "$set/" --only-show-errors --exclude SHA256SUMS --exclude refhir.sqlite --exclude refhir.dump
    check "$set" prepared.sha256 refhir.sqlite refhir.dump
    # A key prepared from the old manifest.json is used when describe changed only its version.
    [ "$DRY_RUN" = 1 ] || [ "$(cat "$set/manifest.sha256")" = "$manifest" ] ||
      { [ -n "$same_counts" ] && [ "$(cat "$set/manifest.sha256")" = "$same_counts" ]; } ||
      die "$s3/$prepared was prepared from another manifest.json: remove that key to prepare it again"
  else
    missing=("${backends[@]}")
    run rm -f "$set/manifest.sha256" "$set/prepared.sha256"
    [ "$DRY_RUN" = 1 ] || echo "$manifest" > "$set/manifest.sha256"
  fi
  if [ ${#missing[@]} -gt 0 ]; then
    # A database that an earlier prepare of this key saved is kept: its .packages file is written
    # last. It is checked again when it failed its check, or when manifest.json is newer.
    local todo=() recheck=() flags=(--refhir-bin "$dir/refhir" --package-bundle "$dir/refhir-packages.bundle")
    for backend in "${missing[@]}"; do
      file=$(database_of "$backend")
      made+=("$file" "$file.packages" "load-$backend.json")
      if [ "$DRY_RUN" != 1 ] && [ -e "$set/$file" ] && [ -e "$set/$file.packages" ] && [ "$(cat "$set/$file.packages")" = "$packages" ]; then
        if [ -e "$set/$file.unchecked" ] || [ ! "$set/$file.packages" -nt "$set/manifest.json" ]; then
          echo "$file from an earlier prepare: checking it against manifest.json again"
          recheck+=("$backend")
        else
          echo "$file from an earlier prepare"
        fi
      else
        run rm -f "$set/$file" "$set/$file.packages" "$set/$file.unchecked" "$set/load-$backend.json"
        todo+=("$backend")
      fi
    done
    if [ ${#recheck[@]} -gt 0 ]; then
      run "$dir/data" prepare --check --dir "$set" --backends "$(IFS=,; echo "${recheck[*]}")" "${flags[@]}"
    fi
    if [ ${#todo[@]} -gt 0 ]; then
      run "$dir/data" prepare --dir "$set" --backends "$(IFS=,; echo "${todo[*]}")" "${flags[@]}"
    fi
    # The key keeps the lines of the backends it already has.
    if [ "$DRY_RUN" = 1 ]; then
      shown sha256sum "${made[@]}" ">>" "$set/prepared.sha256"
    else
      (cd "$set" && { grep -v -E "  ($(IFS='|'; echo "${made[*]//./\\.}"))\$" prepared.sha256 2> /dev/null || true; sha256sum "${made[@]}"; } | sort -k2) > "$set/prepared.sha256.part"
      mv "$set/prepared.sha256.part" "$set/prepared.sha256"
    fi
    for name in "${made[@]}"; do
      run aws s3 cp "$set/$name" "$s3/$prepared/$name" --only-show-errors
    done
    run aws s3 cp "$set/prepared.sha256" "$s3/$prepared/SHA256SUMS" --only-show-errors
    run rm -f "$set/refhir.sqlite" "$set/refhir.dump"
    echo "prepared ${missing[*]} in $s3/$prepared"
  fi
  [ -z "${SUDO_USER:-}" ] || run chown -R "$SUDO_USER:" "$set"
  [ "$DRY_RUN" = 1 ] || echo "$prepared" > "$dir/prepared.key"
}

fetch() {
  local key=$1 file=$2
  case "$file" in refhir.sqlite | refhir.dump) ;; *) die "fetch refhir.sqlite or refhir.dump" ;; esac
  need_aws
  run aws s3 cp "$s3/$key/SHA256SUMS" "$dir/prepared.sha256" --only-show-errors
  run aws s3 cp "$s3/$key/$file.packages" "$dir/$file.packages" --only-show-errors
  if [ "$DRY_RUN" = 1 ]; then
    run aws s3 cp "$s3/$key/$file" "$dir/$file" --only-show-errors
    shown sha256sum --check --strict "<the lines of $file and $file.packages>"
    return
  fi
  (cd "$dir" && grep -E "^[0-9a-f]{64}  ${file//./\\.}(\\.packages)?\$" prepared.sha256) > "$dir/$file.sha256"
  [ "$(wc -l < "$dir/$file.sha256")" = 2 ] || die "$s3/$key/SHA256SUMS does not list $file and $file.packages"
  # A copy from an earlier setup is kept when it is the same.
  if ! (cd "$dir" && sha256sum --check --quiet --strict "$file.sha256" > /dev/null 2>&1); then
    aws s3 cp "$s3/$key/$file" "$dir/$file" --only-show-errors
    (cd "$dir" && sha256sum --check --quiet --strict "$file.sha256") || die "$file does not match $s3/$key/SHA256SUMS"
  fi
  echo "$file from $s3/$key"
}

# The id and start time of a run.json: two runs of one name on other machines differ in the second.
run_of() { # file
  jq -r '[.id, .started_at] | join(" ")' "$1"
}

# results refuses a key that holds the run.json of another run.
results() {
  local folder=${1%/} name key found theirs ours
  [ -d "$folder" ] || [ "$DRY_RUN" = 1 ] || die "no folder $folder"
  name=$(basename "$folder")
  key=bench/results/$name
  need_aws
  found=None
  [ "${DRY_RUN_FOUND:-0}" = 1 ] && found=$key/run.json
  found=$(run_out "$found" aws s3api list-objects-v2 --bucket "$BENCH_BUCKET" --prefix "$key/run.json" \
    --max-items 1 --query 'Contents[0].Key' --output text)
  if [ "$found" = "$key/run.json" ] && [ "$DRY_RUN" != 1 ]; then
    theirs=$(mktemp)
    aws s3 cp "$s3/$key/run.json" "$theirs" --only-show-errors
    ours='no run.json'
    [ ! -e "$folder/run.json" ] || ours=$(run_of "$folder/run.json")
    found=$(run_of "$theirs")
    rm -f "$theirs"
    [ "$found" = "$ours" ] || die "$s3/$key/ holds another run ($found): rename $folder, then upload it again"
  fi
  run aws s3 sync "$folder/" "$s3/$key/" --only-show-errors
  echo "$folder is in $s3/$key/"
}

case "${1:-}" in
  dataset)
    scale=${2:-} put='' backends=sqlite,postgres
    [ -n "$scale" ] || die "dataset SCALE [--backends LIST] [--put-manifest]"
    shift 2
    while [ $# -gt 0 ]; do
      case "$1" in
        --put-manifest) put=$1; shift ;;
        --backends) [ $# -ge 2 ] || die "--backends needs a list"; backends=$2; shift 2 ;;
        *) die "dataset SCALE [--backends LIST] [--put-manifest]" ;;
      esac
    done
    dataset "$scale" "$put" "$backends"
    ;;
  fetch) [ $# = 3 ] || die "fetch KEY FILE"; fetch "$2" "$3" ;;
  results) [ $# = 2 ] || die "results FOLDER"; results "$2" ;;
  *) sed -n '2,12p' "$0" | cut -c3- >&2; exit 2 ;;
esac
