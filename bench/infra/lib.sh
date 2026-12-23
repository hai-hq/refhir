# shellcheck shell=bash
# Shared by the scripts in bench/infra. With DRY_RUN=1, `run` and `run_out` print each command on
# standard error and run none of them.
DRY_RUN=${DRY_RUN:-0}

shown() {
  local out='' word
  for word in "$@"; do
    [[ $word =~ ^[A-Za-z0-9_./:=@,+%-]+$ ]] || word="'${word//\'/\'\\\'\'}'"
    out+="${out:+ }$word"
  done
  [ -z "${BENCH_DB_PASSWORD:-}" ] || out=${out//"$BENCH_DB_PASSWORD"/<password>}
  echo "+ $out" >&2
}

run() {
  if [ "$DRY_RUN" = 1 ]; then shown "$@"; else "$@"; fi
}

# run_out PLACEHOLDER COMMAND...: the output of the command. A dry run prints PLACEHOLDER.
run_out() {
  local placeholder=$1
  shift
  if [ "$DRY_RUN" = 1 ]; then shown "$@"; echo "$placeholder"; else "$@"; fi
}

# exists COMMAND...: whether the command succeeds. A dry run answers no, or yes with DRY_RUN_FOUND=1.
exists() {
  if [ "$DRY_RUN" = 1 ]; then shown "$@"; [ "${DRY_RUN_FOUND:-0}" = 1 ]; return; fi
  "$@" > /dev/null 2>&1
}

# A policy document for an aws command, as file://PATH. A dry run prints the document.
policy_file() { # name, JSON
  local path=${work:?}/$1.json
  printf '%s\n' "$2" > "$path"
  [ "$DRY_RUN" = 1 ] && printf '  %s:\n%s\n' "$path" "$2" >&2
  echo "file://$path"
}

research_bucket() { # account id
  echo "${BUCKET:-haihq-research-$1}"
}
RESEARCH_ROLE=${RESEARCH_ROLE:-refhir-bench-research}
