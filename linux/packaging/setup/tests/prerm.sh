#!/usr/bin/env bash
# prerm retracts Kintrinsic's browser/DNS policy on remove, and only on remove.
# Runs copies of the scripts with stubbed commands and every system path
# moved under a temp dir; refuses to start if a real one would be used.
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
# Every system path the scripts use, moved under $WORK.
to_work() {
    sed -e "s#/usr/sbin#$WORK/sbin#g" -e "s#/etc/#$WORK/etc/#g" -e "s#/var/lib/charter#$WORK/lib#g" \
        -e "s#/usr/share/applications#$WORK/apps#g" "$1"
}
to_work "$HERE/../../debian/prerm" > "$WORK/prerm"
to_work "$HERE/../../debian/postrm" > "$WORK/postrm"
# Refuse to start if a real path or command is left: an absolute path outside
# $WORK (the apt source's content line excepted), or systemctl not stubbed.
left="$(cat "$WORK/prerm" "$WORK/postrm" | sed "s#$WORK/##g" \
    | grep -E "(^|[^A-Za-z0-9_.-])/(etc|var|usr|run|lib|sbin|bin|boot|home)/" \
    | grep -vE '^Signed-By: /usr/share/keyrings/|^#!/bin/sh$|^[[:space:]]*#')"
[ -z "$left" ] || { echo "prerm: refusing to run, a real path is left:
$left" >&2; exit 1; }
[ "$(PATH="$WORK/bin:$PATH" type -P systemctl)" = "$WORK/bin/systemctl" ] \
    || { echo "prerm: refusing to run, systemctl is not stubbed" >&2; exit 1; }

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
mkdir -p "$WORK/lib/cron-guard/kid" "$WORK/lib/dns" "$WORK/apps" "$WORK/etc/apt/sources.list.d"
cp "$HERE/../../apt/kintrinsic.sources" "$WORK/etc/apt/sources.list.d/kintrinsic.sources"
echo job > "$WORK/lib/cron-guard/kid/crontab"; echo 1 > "$WORK/lib/cron-guard/kid.state"; echo k > "$WORK/lib/keys"
: > "$WORK/apps/charter-approved-1001-abc.desktop"; : > "$WORK/apps/charter-approved-abc.desktop"; : > "$WORK/apps/firefox.desktop"
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" remove >/dev/null 2>&1
if [ -e "$WORK/apps/charter-approved-1001-abc.desktop" ]; then echo "ok   - remove keeps approved launchers with their programs"; else echo "FAIL - remove dropped launchers"; fails=$((fails + 1)); fi
if [ ! -e "$WORK/etc/apt/sources.list.d/kintrinsic.sources" ]; then echo "ok   - remove takes the unedited apt source"; else echo "FAIL - remove left the apt source"; fails=$((fails + 1)); fi
printf '# edited\n' > "$WORK/etc/apt/sources.list.d/kintrinsic.sources"
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" purge >/dev/null 2>&1
if [ -f "$WORK/lib/cron-guard/kid/crontab" ] && [ ! -e "$WORK/lib/keys" ] && [ ! -e "$WORK/lib/dns" ]; then echo "ok   - purge keeps saved jobs, removes the rest"; else echo "FAIL - purge lost saved jobs or kept state"; fails=$((fails + 1)); fi
if [ -z "$(ls "$WORK/apps" | grep charter-approved)" ] && [ -e "$WORK/apps/firefox.desktop" ]; then echo "ok   - purge removes approved launchers, and only those"; else echo "FAIL - purge left approved launchers or removed another"; fails=$((fails + 1)); fi
if [ -e "$WORK/etc/apt/sources.list.d/kintrinsic.sources" ]; then echo "ok   - an edited apt source is kept"; else echo "FAIL - an edited apt source was removed"; fails=$((fails + 1)); fi
rm -rf "$WORK/lib"; mkdir -p "$WORK/lib/cron-guard"; : > "$WORK/lib/cron-guard/kid.optout"; echo k > "$WORK/lib/keys"
PATH="$WORK/bin:$PATH" sh "$WORK/postrm" purge >/dev/null 2>&1
if [ ! -e "$WORK/lib" ]; then echo "ok   - purge with nothing saved removes everything"; else echo "FAIL - purge left state"; fails=$((fails + 1)); fi
[ "$fails" -eq 0 ]
