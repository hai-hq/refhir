#!/bin/sh
# Checks that a file made by `refhir package-bundle` holds exactly the packages listed in a file of
# expected SHA-256 values, and that each was downloaded from a tarball with that SHA-256.
#
#   scripts/verify-package-bundle.sh refhir-packages.bundle [deploy/fhir-packages.sha256]
#
# The expected file has one line per package, "<sha256>  <name>@<version>", like sha256sum
# output. Lines that start with # are comments. POSIX sh, gzip, grep, sed, and sort only: it runs
# in the image build and on every release runner.
set -eu

bundle=${1:?usage: verify-package-bundle.sh BUNDLE [EXPECTED]}
expected=${2:-$(dirname "$0")/../deploy/fhir-packages.sha256}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The header is the first line of the gzip stream. gzip stops early when head closes the pipe.
{ gzip -dc "$bundle" 2>/dev/null || true; } | head -n 1 > "$work/header"
grep -q '"format":' "$work/header" || { echo "verify-package-bundle: $bundle has no header" >&2; exit 1; }

sed -n 's/.*"packages":\[\([^]]*\)\].*/\1/p' "$work/header" | tr ',' '\n' | tr -d '"' \
  | grep -v '^$' | sort > "$work/packages"
grep -o '"package":"[^"]*","sha256":"[0-9a-f]*"' "$work/header" \
  | sed 's/"package":"\([^"]*\)","sha256":"\([0-9a-f]*\)"/\2  \1/' | sort -k 2 > "$work/sources"
sed 's/^[0-9a-f]*  //' "$work/sources" > "$work/sourced"
grep -v '^#' "$expected" | grep -v '^[[:space:]]*$' | sort -k 2 > "$work/expected"

status=0
if ! cmp -s "$work/packages" "$work/sourced"; then
  echo "verify-package-bundle: these packages have no recorded download (not from a registry):" >&2
  comm -23 "$work/packages" "$work/sourced" >&2
  status=1
fi
if ! cmp -s "$work/sources" "$work/expected"; then
  echo "verify-package-bundle: the packages differ from $expected (< bundle, > expected):" >&2
  diff "$work/sources" "$work/expected" >&2 || true
  status=1
fi
if [ "$status" = 0 ]; then
  echo "verify-package-bundle: $(wc -l < "$work/sources" | tr -d ' ') packages match $expected"
fi
exit "$status"
