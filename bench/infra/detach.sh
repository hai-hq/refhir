#!/usr/bin/env bash
# Runs a command as a systemd unit, as root, so that it keeps running when the ssh connection
# stops, and shows its output until it ends. Run it again with the same name to wait for that
# unit: a unit that has ended reports its result and runs nothing again.
#   detach.sh NAME COMMAND...
set -euo pipefail
unit=refhir-bench-$1
shift
if ! systemctl is-active -q "$unit"; then
  systemctl reset-failed "$unit" 2> /dev/null || true
  systemd-run --quiet --unit="$unit" --property=RemainAfterExit=yes --setenv=SUDO_USER="${SUDO_USER:-}" "$@"
fi
journalctl --follow --output=cat --lines=all _SYSTEMD_INVOCATION_ID="$(systemctl show --property=InvocationID --value "$unit")" &
follow=$!
while [ "$(systemctl show --property=SubState --value "$unit")" = running ]; do sleep 5; done
sleep 2
kill "$follow" 2> /dev/null || true
result=$(systemctl show --property=Result --value "$unit")
systemctl stop "$unit"
systemctl reset-failed "$unit" 2> /dev/null || true
[ "$result" = success ] || { echo "detach.sh: $unit ended with $result" >&2; exit 1; }
