#!/usr/bin/env bash
# prerm retracts Kintrinsic's browser/DNS policy on remove, and only on remove.
# Runs a copy of the script with stubbed commands and a fake /usr/sbin.
# Run: bash linux/packaging/setup/tests/prerm.sh
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/sbin" "$WORK/bin"
printf '#!/bin/sh\nexit 0\n' > "$WORK/bin/systemctl"
printf '#!/bin/sh\necho "$@" >> "%s/calls"\n' "$WORK" > "$WORK/sbin/charter-recovery"
chmod +x "$WORK/bin/systemctl" "$WORK/sbin/charter-recovery"
sed "s#/usr/sbin#$WORK/sbin#g" "$HERE/../../debian/prerm" > "$WORK/prerm"

fails=0
run() { rm -f "$WORK/calls"; PATH="$WORK/bin:$PATH" sh "$WORK/prerm" "$@"; }
run remove
if grep -qx -- '--retract-web-policy' "$WORK/calls" 2>/dev/null; then echo "ok   - remove retracts"; else echo "FAIL - remove did not retract"; fails=$((fails + 1)); fi
for action in upgrade deconfigure failed-upgrade; do
    run "$action"
    if [ ! -e "$WORK/calls" ]; then echo "ok   - $action does not retract"; else echo "FAIL - $action retracted"; fails=$((fails + 1)); fi
done
[ "$fails" -eq 0 ]
