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
printf '#!/bin/sh\necho "setup $@" >> "%s/calls"\nexit "${FAKE_SETUP_RC:-0}"\n' "$WORK" > "$WORK/sbin/charter-setup"
chmod +x "$WORK/bin/systemctl" "$WORK/sbin/charter-recovery" "$WORK/sbin/charter-setup"
sed "s#/usr/sbin#$WORK/sbin#g" "$HERE/../../debian/prerm" > "$WORK/prerm"

fails=0
run() { rm -f "$WORK/calls"; PATH="$WORK/bin:$PATH" sh "$WORK/prerm" "$@"; }
run remove
if grep -qx -- '--retract-web-policy' "$WORK/calls" 2>/dev/null; then echo "ok   - remove retracts"; else echo "FAIL - remove did not retract"; fails=$((fails + 1)); fi
if grep -qx -- 'setup --undo-cron-all' "$WORK/calls" 2>/dev/null; then echo "ok   - remove undoes every ward's cron/at"; else echo "FAIL - remove did not undo cron/at"; fails=$((fails + 1)); fi
FAKE_SETUP_RC=1 run remove; rc=$?
if [ "$rc" = 0 ]; then echo "ok   - a failed undo does not block removal"; else echo "FAIL - removal blocked ($rc)"; fails=$((fails + 1)); fi
for action in upgrade deconfigure failed-upgrade; do
    run "$action"
    if [ ! -e "$WORK/calls" ]; then echo "ok   - $action does not retract or undo"; else echo "FAIL - $action retracted"; fails=$((fails + 1)); fi
done

# postrm purge: everything goes except saved cron/at jobs.
sed -e "s#/var/lib/charter#$WORK/lib#g" -e "s#/usr/share/applications#$WORK/apps#g" \
    "$HERE/../../debian/postrm" > "$WORK/postrm"
mkdir -p "$WORK/lib/cron-guard/kid" "$WORK/lib/dns" "$WORK/apps"
echo job > "$WORK/lib/cron-guard/kid/crontab"; echo 1 > "$WORK/lib/cron-guard/kid.state"; echo k > "$WORK/lib/keys"
: > "$WORK/apps/charter-approved-1001-abc.desktop"; : > "$WORK/apps/charter-approved-abc.desktop"; : > "$WORK/apps/firefox.desktop"
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" remove >/dev/null 2>&1
if [ -e "$WORK/apps/charter-approved-1001-abc.desktop" ]; then echo "ok   - remove keeps approved launchers with their programs"; else echo "FAIL - remove dropped launchers"; fails=$((fails + 1)); fi
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" purge >/dev/null 2>&1
if [ -f "$WORK/lib/cron-guard/kid/crontab" ] && [ ! -e "$WORK/lib/keys" ] && [ ! -e "$WORK/lib/dns" ]; then echo "ok   - purge keeps saved jobs, removes the rest"; else echo "FAIL - purge lost saved jobs or kept state"; fails=$((fails + 1)); fi
if [ -z "$(ls "$WORK/apps" | grep charter-approved)" ] && [ -e "$WORK/apps/firefox.desktop" ]; then echo "ok   - purge removes approved launchers, and only those"; else echo "FAIL - purge left approved launchers or removed another"; fails=$((fails + 1)); fi
rm -rf "$WORK/lib"; mkdir -p "$WORK/lib/cron-guard"; : > "$WORK/lib/cron-guard/kid.optout"; echo k > "$WORK/lib/keys"
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" purge >/dev/null 2>&1
if [ ! -e "$WORK/lib" ]; then echo "ok   - purge with nothing saved removes everything"; else echo "FAIL - purge left state"; fails=$((fails + 1)); fi
[ "$fails" -eq 0 ]
