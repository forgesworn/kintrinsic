#!/usr/bin/env bash
# Tests for charter-setup's usable-administrator check and cron/at guard.
# No root, no real system files: everything runs against a fixture root
# (CHARTER_SETUP_ROOT), and every command that would change accounts,
# services or processes is a stub. It refuses to start if a real one would
# be used. Run: bash linux/packaging/setup/tests/admin-and-cron.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export CHARTER_SETUP_ROOT="$WORK"
export CHARTER_SETUP_TODAY=20000
# shellcheck source=../charter-setup
source "$HERE/../charter-setup"
SETUP_ROOT="$WORK"; set +e   # sourcing turns on set -e

# The commands that change the real system: functions here (re-made after
# each `source`), and the first thing on PATH for the script run as a whole.
# Each records its call and fails.
CHANGERS="gpasswd groupdel groupadd usermod systemctl loginctl zenity sudo"
STUB="$WORK/stub"
mkdir -p "$STUB"
for c in $CHANGERS; do
    printf '#!/bin/sh\necho "%s $*" >> "%s/stub-calls"\nexit 1\n' "$c" "$WORK" > "$STUB/$c"
    chmod 0755 "$STUB/$c"
done
stub_system() {
    local c
    for c in $CHANGERS; do
        eval "$c() { echo \"$c \$*\" >> \"\$WORK/stub-calls\"; return 1; }"
    done
    _kill_pid() { echo "kill $*" >> "$WORK/stub-calls"; return 0; }
}
stub_system
# Refuse to start if anything here could reach the real system.
refuse() { echo "admin-and-cron: refusing to run: $*" >&2; exit 1; }
[ "$SETUP_ROOT" = "$WORK" ] && [ "$(_cron_state_dir)" = "$WORK/var/lib/charter/cron-guard" ] \
    && [ "$SETUP_LOCK" = "$WORK/run/kintrinsic-setup.lock" ] || refuse "the fixture root is not in use"
for c in $CHANGERS _kill_pid; do
    [ "$(type -t "$c")" = function ] || refuse "$c is not stubbed"
    [ "$c" = _kill_pid ] || [ "$(PATH="$STUB:$PATH" type -P "$c")" = "$STUB/$c" ] || refuse "$c is not stubbed on PATH"
done

fails=0
check() { # <description> <command...>
    local d="$1"; shift
    if "$@"; then echo "ok   - $d"; else echo "FAIL - $d"; fails=$((fails + 1)); fi
}
admins() { usable_other_admins "$1" | tr '\n' ' ' | sed 's/ $//'; }
is() { [ "$1" = "$2" ]; }
has() { [[ "$1" == *"$2"* ]]; }

mkdir -p "$WORK/etc" "$WORK/run"
cat > "$WORK/etc/passwd" <<'P'
root:x:0:0:root:/root:/bin/bash
kid:x:1001:1001::/srv/kid:/bin/bash
dad:x:1000:1000::/srv/dad:/bin/bash
locked:x:1002:1002::/srv/locked:/bin/bash
nologin:x:1003:1003::/srv/nologin:/usr/sbin/nologin
expired:x:1004:1004::/srv/expired:/bin/bash
nopass:x:1005:1005::/srv/nopass:/bin/bash
sys:x:999:999::/:/bin/bash
primary:x:1006:27:primary admin:/srv/primary:/bin/bash
pwold:x:1007:1007::/srv/pwold:/bin/bash
noshadow:x:1008:1008::/srv/noshadow:/bin/bash
notadmin:x:1009:1009::/srv/notadmin:/bin/bash
sibling:x:1010:1010::/srv/sibling:/bin/bash
P
cat > "$WORK/etc/group" <<'G'
sudo:x:27:dad,locked,nologin,expired,nopass,sys,kid,pwold,noshadow,root,sibling
charter-managed:x:990:sibling
G
cat > "$WORK/etc/shadow" <<'S'
root:!:19000:0:99999:7:::
kid:$6$h:19000:0:99999:7:::
dad:$6$h:19000:0:99999:7:::
locked:!$6$h:19000:0:99999:7:::
nologin:$6$h:19000:0:99999:7:::
expired:$6$h:19000:0:99999:7::19999:
nopass:*:19000:0:99999:7:::
sys:$6$h:19000:0:99999:7:::
primary:$6$h:19000:0:99999:7:::
pwold:$6$h:15000:0:90:7:30:
sibling:$6$h:19000:0:99999:7:::
S
# notadmin and noshadow: notadmin is in no admin group; noshadow has no shadow row.

check "only the usable admin counts (not locked, shell-less, expired, no-password, system, ward, shadow-less, password-expired)" \
    is "$(admins kid)" "dad primary"
check "the managed account is never counted as its own backup" \
    is "$(admins dad)" "kid primary"

# root with a usable password counts; root locked does not
sed -i 's/^root:!:/root:$6$h:/' "$WORK/etc/shadow"
check "root with a usable password counts" is "$(admins kid)" "dad primary root"
sed -i 's/^root:\$6\$h:/root:!:/' "$WORK/etc/shadow"

# the sole-admin case: the only other listed accounts are all unusable
cat > "$WORK/etc/group" <<'G'
sudo:x:27:kid,locked,nologin,expired,nopass
G
sed -i '/^primary:/d' "$WORK/etc/passwd"
check "sole usable admin leaves nobody else" is "$(admins kid)" ""

echo
echo "== cron/at guard =="
reset_fixture() {
    rm -rf "$WORK/etc/cron.allow" "$WORK/etc/cron.deny" "$WORK/etc/at.allow" "$WORK/etc/at.deny" \
        "$WORK/var" "$WORK/etc/os-release"
    mkdir -p "$WORK/var/spool/cron/crontabs" "$WORK/var/spool/cron/atjobs"
    CRON_REPORT=""
}
ME="$(id -un)"

# Debian-like, neither file: cron.deny created naming only the ward; at untouched.
reset_fixture
echo 'ID=linuxmint
ID_LIKE="ubuntu debian"' > "$WORK/etc/os-release"
cron_guard_apply "$ME"
check "cron.deny created with only the ward" is "$(cat "$WORK/etc/cron.deny")" "$ME"
check "at: no file invented when neither exists (default is root-only)" \
    bash -c "[ ! -e '$WORK/etc/at.deny' ] && [ ! -e '$WORK/etc/at.allow' ]"
cron_guard_undo "$ME"
check "undo removes the cron.deny it created" bash -c "[ ! -e '$WORK/etc/cron.deny' ]"

# Not Debian-like, neither file: nothing created, warning reported.
reset_fixture
echo 'ID=fedora' > "$WORK/etc/os-release"
cron_guard_apply "$ME"
check "non-Debian default unknown: no cron.deny created" bash -c "[ ! -e '$WORK/etc/cron.deny' ]"
check "non-Debian: guardian is warned" bash -c "[[ '$CRON_REPORT' == *WARNING* ]]"

# Existing deny files: ward appended, others untouched, restored exactly on undo.
reset_fixture
printf 'alice\nbob' > "$WORK/etc/cron.deny"        # no trailing newline
printf 'carol\n' > "$WORK/etc/at.deny"
chmod 0640 "$WORK/etc/cron.deny"
cron_guard_apply "$ME"
check "ward appended to cron.deny, others kept" is "$(tr '\n' ' ' < "$WORK/etc/cron.deny")" "alice bob $ME "
check "ward appended to at.deny" is "$(tr '\n' ' ' < "$WORK/etc/at.deny")" "carol $ME "
check "mode preserved" is "$(stat -c %a "$WORK/etc/cron.deny")" "640"
cron_guard_apply "$ME"
check "second apply is idempotent" is "$(grep -c "^$ME\$" "$WORK/etc/cron.deny")" "1"
cron_guard_undo "$ME"
check "undo restores cron.deny" is "$(tr '\n' ' ' < "$WORK/etc/cron.deny")" "alice bob "
check "undo restores at.deny" is "$(tr '\n' ' ' < "$WORK/etc/at.deny")" "carol "

# Allow files win: the ward is removed from them, never added to a deny file.
reset_fixture
printf 'alice\n%s\n' "$ME" > "$WORK/etc/cron.allow"
printf '%s\n' "$ME" > "$WORK/etc/at.allow"
printf 'zed\n' > "$WORK/etc/cron.deny"
cron_guard_apply "$ME"
check "ward removed from cron.allow, alice kept" is "$(cat "$WORK/etc/cron.allow")" "alice"
check "deny file untouched when an allow file exists" is "$(cat "$WORK/etc/cron.deny")" "zed"
check "ward removed from at.allow" bash -c "! grep -qx '$ME' '$WORK/etc/at.allow'"
cron_guard_undo "$ME"
check "undo re-lists the ward in cron.allow" bash -c "grep -qx '$ME' '$WORK/etc/cron.allow' && grep -qx alice '$WORK/etc/cron.allow'"
check "undo re-lists the ward in at.allow" bash -c "grep -qx '$ME' '$WORK/etc/at.allow'"

# Existing jobs moved aside, root-only, restored by undo; others untouched.
reset_fixture
printf 'alice\n' > "$WORK/etc/cron.deny"
printf '* * * * * echo hi\n' > "$WORK/var/spool/cron/crontabs/$ME"
printf '* * * * * echo other\n' > "$WORK/var/spool/cron/crontabs/someoneelse"
printf '#!/bin/sh\n' > "$WORK/var/spool/cron/atjobs/a00001a01234"
printf '1' > "$WORK/var/spool/cron/atjobs/.SEQ"
cron_guard_apply "$ME"
check "ward crontab moved out of the spool" bash -c "[ ! -e '$WORK/var/spool/cron/crontabs/$ME' ]"
check "another user's crontab untouched" bash -c "[ -e '$WORK/var/spool/cron/crontabs/someoneelse' ]"
check "at job moved aside" bash -c "[ ! -e '$WORK/var/spool/cron/atjobs/a00001a01234' ]"
check ".SEQ untouched" bash -c "[ -e '$WORK/var/spool/cron/atjobs/.SEQ' ]"
check "aside directory is root-only (0700)" is "$(stat -c %a "$WORK/var/lib/charter/cron-guard/$ME")" "700"
check "guardian is told about the jobs" bash -c "[[ '$CRON_REPORT' == *'had a crontab'* && '$CRON_REPORT' == *'at job'* ]]"
cron_guard_undo "$ME"
check "crontab restored" bash -c "grep -q 'echo hi' '$WORK/var/spool/cron/crontabs/$ME'"
check "at job restored" bash -c "[ -e '$WORK/var/spool/cron/atjobs/a00001a01234' ]"

echo
echo "== rollback after a failed setup =="
GROUPS_NOW="$WORK/groups-now"
id() { if [ "$1" = -nG ]; then cat "$GROUPS_NOW"; else command id "$@"; fi; }
gpasswd() { # -a|-d <user> <group>
    case "$1" in
        -a) printf '%s ' "$3" >> "$GROUPS_NOW" ;;
        -d) sed -i "s/\\b$3\\b//" "$GROUPS_NOW" ;;
    esac
}
groupdel() { :; }
reset_fixture
MANAGED_USER="$ME"
PRE_GROUPS="kid sudo adm"
echo "kid charter-managed" > "$GROUPS_NOW"          # sudo, adm stripped; ward group added
ROLLBACK_ARMED=1
CREATED_MANAGED_GROUP=1
rollback_setup
check "rollback re-adds the stripped admin groups" bash -c "grep -qw sudo '$GROUPS_NOW' && grep -qw adm '$GROUPS_NOW'"
check "rollback takes the ward out of charter-managed" bash -c "! grep -qw charter-managed '$GROUPS_NOW'"
check "rollback disarms itself" is "$ROLLBACK_ARMED" "0"
echo "kid" > "$GROUPS_NOW"
rollback_setup
check "a disarmed rollback changes nothing" is "$(cat "$GROUPS_NOW")" "kid"
unset -f id; stub_system

echo "== re-run rollback keeps what the earlier run did =="
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
cron_guard_apply "$ME"                                  # the earlier, successful run
SKIP="$(wc -l < "$(_state_file "$ME")" | tr -d ' ')"
printf '* * * * * echo late\n' > "$WORK/var/spool/cron/crontabs/$ME"   # appears before the re-run
cron_guard_apply "$ME"                                  # the failing re-run
MANAGED_USER="$ME"; CRON_STATE_SKIP="$SKIP"; PRE_GROUPS=""; ROLLBACK_ARMED=1
rollback_setup 2>/dev/null
check "rollback restores what the re-run moved" bash -c "grep -q late '$WORK/var/spool/cron/crontabs/$ME'"
check "rollback keeps the earlier run's deny entry" bash -c "grep -qx '$ME' '$WORK/etc/cron.deny'"
check "the earlier run's record survives" bash -c "[ -s '$WORK/var/lib/charter/cron-guard/$ME.state' ]"
cron_guard_undo "$ME"

id() { if [ "$1" = -nG ]; then cat "$GROUPS_NOW"; else command id "$@"; fi; }
gpasswd() { case "$1" in -a) printf '%s ' "$3" >> "$GROUPS_NOW" ;; -d) sed -i "s/\\b$3\\b//" "$GROUPS_NOW" ;; esac; }
groupdel() { :; }
# A re-run, its starting point read the way setup reads it: the first run
# stripped sudo (its backup says so) and made charter-managed; adm was given
# back by hand since, and this run strips it again before failing.
mkdir -p "$WORK/var/lib/charter/setup-backup"
echo "kid sudo adm" > "$WORK/var/lib/charter/setup-backup/kid.groups"
printf 'sudo:x:27:dad\ncharter-managed:x:990:kid\n' > "$WORK/etc/group"
printf 'added\tcron.deny\nadded\tat.deny\n' > "$(_state_file kid)"
echo "kid charter-managed adm" > "$GROUPS_NOW"
MANAGED_USER=kid; PRE_GROUPS=""; CRON_STATE_SKIP=""; CREATED_MANAGED_GROUP=1
record_starting_point
check "a re-run's starting point is the account now, and the record's length now" \
    is "$PRE_GROUPS|$CRON_STATE_SKIP|$CREATED_MANAGED_GROUP" "kid charter-managed adm|2|0"
gpasswd -d kid adm                                     # this run's change
ROLLBACK_ARMED=1
rollback_setup 2>/dev/null
check "re-run rollback re-adds only what this run stripped" bash -c "grep -qw adm '$GROUPS_NOW' && ! grep -qw sudo '$GROUPS_NOW'"
check "re-run rollback keeps the earlier charter-managed membership" bash -c "grep -qw charter-managed '$GROUPS_NOW'"
check "re-run rollback keeps the earlier run's cron record" is "$(wc -l < "$(_state_file kid)" | tr -d ' ')" 2
rm -f "$(_state_file kid)"
printf 'sudo:x:27:dad\n' > "$WORK/etc/group"
record_starting_point
check "a first run notes that it makes charter-managed" is "$CREATED_MANAGED_GROUP" 1

echo
echo "== rollback after SIGHUP: stderr gone, set -e on =="
echo "kid charter-managed" > "$GROUPS_NOW"
PRE_GROUPS="kid sudo adm"; ROLLBACK_ARMED=1; CREATED_MANAGED_GROUP=0; ENV_TMP=""
( set -e; on_exit ) 2>&-
check "on_exit restores every group with stderr closed" bash -c "grep -qw sudo '$GROUPS_NOW' && grep -qw adm '$GROUPS_NOW'"
unset -f id; stub_system

echo
echo "== record first, never overwrite, cope with a step recorded but not done =="
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
mkdir -p "$WORK/var/lib/charter/cron-guard"
touch "$WORK/var/lib/charter/cron-guard/$ME.state"; chmod 0444 "$WORK/var/lib/charter/cron-guard/$ME.state"
printf 'job\n' > "$WORK/var/spool/cron/crontabs/$ME"
if [ "$(id -u)" != 0 ]; then
    cron_guard_apply "$ME" 2>/dev/null; rc=$?
    check "an unwritable record stops setup before any change" bash -c "[ $rc -ne 0 ] && [ ! -e '$WORK/etc/cron.deny' ] && [ -e '$WORK/var/spool/cron/crontabs/$ME' ]"
fi
chmod 0644 "$WORK/var/lib/charter/cron-guard/$ME.state"; rm -f "$WORK/var/lib/charter/cron-guard/$ME.state"
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
mkdir -p "$WORK/var/lib/charter/cron-guard/$ME"
printf 'older saved copy\n' > "$WORK/var/lib/charter/cron-guard/$ME/crontab"
printf 'newer job\n' > "$WORK/var/spool/cron/crontabs/$ME"
cron_guard_apply "$ME"
check "an existing saved copy is never overwritten" bash -c "grep -q 'older saved copy' '$WORK/var/lib/charter/cron-guard/$ME/crontab' && grep -q 'newer job' '$WORK/var/lib/charter/cron-guard/$ME/crontab.1'"
# A record whose step never happened: undo must not fail or invent files.
reset_fixture
mkdir -p "$WORK/var/lib/charter/cron-guard/$ME"
printf 'crontab\t%s\t%s\n' "$WORK/var/spool/cron/crontabs/$ME" "$WORK/var/lib/charter/cron-guard/$ME/crontab" > "$WORK/var/lib/charter/cron-guard/$ME.state"
printf 'added\tcron.deny\n' >> "$WORK/var/lib/charter/cron-guard/$ME.state"
cron_guard_undo "$ME"; rc=$?
check "undo copes with steps recorded but not done" bash -c "[ $rc -eq 0 ] && [ ! -e '$WORK/var/spool/cron/crontabs/$ME' ]"

echo
echo "== running crontab/at processes of the ward are ended, nobody else's =="
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
mkdir -p "$WORK/proc/101" "$WORK/proc/102" "$WORK/proc/103" "$WORK/proc/104"
MYUID="$(command id -u)"
printf 'Uid:\t%s\t%s\t%s\t%s\n' "$MYUID" "$MYUID" "$MYUID" "$MYUID" > "$WORK/proc/101/status"; ln -s /usr/bin/crontab "$WORK/proc/101/exe"
printf 'Uid:\t%s\t%s\t%s\t%s\n' "$MYUID" "$MYUID" "$MYUID" "$MYUID" > "$WORK/proc/102/status"; ln -s /usr/bin/vim.basic "$WORK/proc/102/exe"
printf 'Uid:\t%s\t%s\t%s\t%s\n' "$((MYUID + 1))" "$((MYUID + 1))" "$((MYUID + 1))" "$((MYUID + 1))" > "$WORK/proc/103/status"; ln -s /usr/bin/crontab "$WORK/proc/103/exe"
printf 'Uid:\t%s\t%s\t%s\t%s\n' "$MYUID" "$MYUID" "$MYUID" "$MYUID" > "$WORK/proc/104/status"; ln -s "/usr/bin/at (deleted)" "$WORK/proc/104/exe"
KILLED=""
_kill_pid() { KILLED="$KILLED $1"; return 0; }
cron_guard_apply "$ME"
check "only the ward's own crontab and at processes were ended" is "$(echo $KILLED | tr ' ' '\n' | sort -u | tr '\n' ' ')" "101 104 "
source "$HERE/../charter-setup"; set +e; SETUP_ROOT="$WORK"; stub_system
rm -rf "$WORK/proc"
# a job saved between the first and second look is still caught
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
_cron_sweep_orig="$(declare -f _end_ward_scheduler_procs)"
_end_ward_scheduler_procs() { # first call: nothing; second call: a late save lands
    SWEEPS=$(( ${SWEEPS:-0} + 1 ))
    [ "$SWEEPS" = 2 ] && printf 'late\n' > "$WORK/var/spool/cron/crontabs/$ME"
    return 0
}
cron_guard_apply "$ME"
check "a crontab saved after the first look is moved by the second" bash -c "[ ! -e '$WORK/var/spool/cron/crontabs/$ME' ]"
eval "$_cron_sweep_orig"

echo
echo "== sudo must really grant root =="
sudo() { cat "$SUDO_OUT"; }
SUDO_OUT="$WORK/sudo.out"
printf 'User x may run the following commands on h:\n    (ALL : ALL) ALL\n' > "$SUDO_OUT"
sudo_grants_root x; check "(ALL : ALL) ALL counts" is "$?" 0
printf 'User x may run the following commands on h:\n    (ALL) NOPASSWD: ALL\n' > "$SUDO_OUT"
sudo_grants_root x; check "NOPASSWD: ALL counts" is "$?" 0
printf 'User x may run the following commands on h:\n    (root) /usr/bin/apt\n' > "$SUDO_OUT"
sudo_grants_root x; check "a single command does not" is "$?" 1
printf 'User x may run the following commands on h:\n    (ALL : ALL) ALL, !/bin/sh\n' > "$SUDO_OUT"
sudo_grants_root x; check "ALL with exclusions is not matched as blanket" is "$?" 1
printf 'User x is not allowed to run sudo on h.\n' > "$SUDO_OUT"
sudo_grants_root x; check "not allowed to run sudo does not count" is "$?" 1
printf 'garbled\n' > "$SUDO_OUT"
sudo_grants_root x; check "unrecognised output is undetermined" is "$?" 2
# wheel/admin membership with no grant on this machine
cat > "$WORK/etc/group" <<'G'
sudo:x:27:kid
wheel:x:28:dad
G
printf 'User dad is not allowed to run sudo on h.\n' > "$SUDO_OUT"
check "a group member sudo grants nothing is not a usable admin" is "$(verified_other_admins kid)" ""
printf 'User dad may run the following commands on h:\n    (ALL) ALL\n' > "$SUDO_OUT"
check "a group member sudo grants root is" is "$(verified_other_admins kid)" "dad"
printf 'garbled\n' > "$SUDO_OUT"
verified_other_admins kid >/dev/null; check "undetermined with no verified admin is refused (rc 2)" is "$?" 2
stub_system

echo
echo "== opt-out, upgrade and removal (the real script against the fixture) =="
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
printf 'x\n' > "$WORK/var/spool/cron/crontabs/$ME"
run_setup() {
    [ ! -e "$WORK/proc" ] || refuse "a fixture /proc would have the script signal real pids"
    env -u DISPLAY PATH="$STUB:$PATH" CHARTER_SETUP_ROOT="$WORK" bash "$HERE/../charter-setup" "$@" >/dev/null 2>&1
}
run_setup --cron-guard-auto "$ME"
check "the package guard applies to a managed ward" bash -c "grep -qx '$ME' '$WORK/etc/cron.deny'"
run_setup --unmanage "$ME"
check "--unmanage gives cron back" bash -c "[ ! -e '$WORK/etc/cron.deny' ] && grep -q x '$WORK/var/spool/cron/crontabs/$ME'"
run_setup --cron-guard-auto "$ME"
check "an upgrade does not guard a released ward again" bash -c "[ ! -e '$WORK/etc/cron.deny' ]"
if [ "$(id -u)" != 0 ]; then
    # A --cron-guard that fails (its record cannot be written) keeps the release.
    st="$WORK/var/lib/charter/cron-guard/$ME.state"
    : > "$st"; chmod 0444 "$st"
    run_setup --cron-guard "$ME"; rc=$?
    check "a failed --cron-guard keeps the release" bash -c "[ $rc -ne 0 ] && [ -e '$WORK/var/lib/charter/cron-guard/$ME.optout' ]"
    chmod 0644 "$st"; rm -f "$st"
fi
run_setup --cron-guard "$ME"
check "an explicit --cron-guard clears the opt-out and guards" bash -c "grep -qx '$ME' '$WORK/etc/cron.deny'"
run_setup --undo-cron-all
check "package removal undoes every ward's record" bash -c "[ ! -e '$WORK/etc/cron.deny' ] && grep -q x '$WORK/var/spool/cron/crontabs/$ME' && [ ! -e '$WORK/var/lib/charter/cron-guard/$ME.state' ]"
run_setup --cron-guard "$ME"
printf 'someone made a new one\n' > "$WORK/var/spool/cron/crontabs/$ME"
run_setup --undo-cron-all; rc=$?
check "a failed undo is reported and the saved job stays" bash -c "[ $rc -ne 0 ] && grep -q '^x' '$WORK/var/lib/charter/cron-guard/$ME/crontab'"

echo
echo "== one run at a time =="
reset_fixture
echo 'ID=debian' > "$WORK/etc/os-release"
# Setup's first writes (install) fail too, should it ever get past the lock.
mkdir -p "$WORK/stub-install"
printf '#!/bin/sh\necho "install $*" >> "%s/stub-calls"\nexit 1\n' "$WORK" > "$WORK/stub-install/install"
chmod 0755 "$WORK/stub-install/install"
rm -f "$WORK/stub-calls"
run_locked() { env -u DISPLAY PATH="$WORK/stub-install:$STUB:$PATH" CHARTER_SETUP_ROOT="$WORK" bash "$HERE/../charter-setup" "$@" > "$WORK/out" 2>&1; }
( exec 8>>"$WORK/run/kintrinsic-setup.lock"; flock 8; exec sleep 60 ) &
holder=$!
for _ in $(seq 1 50); do flock -n "$WORK/run/kintrinsic-setup.lock" true || break; sleep 0.1; done
run_locked --cron-guard "$ME"; rc=$?
check "--cron-guard while another run holds the lock says so and changes nothing" \
    bash -c "[ $rc -ne 0 ] && [ ! -e '$WORK/etc/cron.deny' ] && grep -q 'another charter-setup is running' '$WORK/out'"
run_locked "$ME"; rc=$?
check "setup while another run holds the lock stops before reading or changing anything" \
    bash -c "[ $rc -ne 0 ] && grep -q 'another Kintrinsic setup is running' '$WORK/out' && [ ! -e '$WORK/stub-calls' ]"
env -u DISPLAY PATH="$STUB:$PATH" CHARTER_SETUP_ROOT="$WORK" bash "$HERE/../charter-setup" --cron-guard-auto "$ME" > "$WORK/out" 2>&1 &
waiter=$!
sleep 1
check "the package's own run waits for the lock" bash -c "kill -0 $waiter && [ ! -e '$WORK/etc/cron.deny' ]"
kill "$holder"; wait "$holder" 2>/dev/null
wait "$waiter"; rc=$?
check "and then does its work" bash -c "[ $rc -eq 0 ] && grep -qx '$ME' '$WORK/etc/cron.deny' && grep -q 'waiting for another' '$WORK/out'"
run_setup --unmanage "$ME"
# A failed setup's dialog may stay up for hours: by then the changes are
# undone and the lock is free, for setup and for anything it started.
lock_free() { flock -n "$SETUP_LOCK" true && echo free || echo held; }
: > "$WORK/order"
( GUI=1; ROLLBACK_ARMED=1
  rollback_setup() { ROLLBACK_ARMED=0; echo "rollback $(lock_free)" >> "$WORK/order"; }
  zenity() { echo "dialog $(lock_free)" >> "$WORK/order"; }
  take_setup_lock && fail "broken" ) 2>/dev/null; rc=$?
check "a failure is undone under the lock, then the lock goes, then the dialog shows" \
    is "$rc $(tr '\n' ';' < "$WORK/order")" "1 rollback held;dialog free;"
( exec 8>>"$SETUP_LOCK"; flock 8; exec sleep 60 ) &
holder=$!
for _ in $(seq 1 50); do [ "$(lock_free)" = held ] && break; sleep 0.1; done
( SETUP_LOCK_WAIT_SECS=1; take_setup_lock wait ) 2>/dev/null; rc=$?
check "the package's wait for the lock ends" is "$rc" 1
env -u DISPLAY PATH="$STUB:$PATH" SETUP_LOCK_WAIT_SECS=1 CHARTER_SETUP_ROOT="$WORK" bash "$HERE/../charter-setup" --cron-guard-auto "$ME" > "$WORK/out" 2>&1; rc=$?
check "and the package can tell that from a failure" bash -c "[ $rc -eq 75 ] && grep -q 'still holds' '$WORK/out'"
kill "$holder"; wait "$holder" 2>/dev/null

echo
echo "== the note about moved jobs =="
CRON_REPORT="  - kid had an at job (a001); moved aside"
check "an at job produces the note" has "$(cron_note_for kid)" "scheduled jobs"
CRON_REPORT="  - kid had a crontab; moved aside"
check "a crontab produces the note" has "$(cron_note_for kid)" "scheduled jobs"
CRON_REPORT="  - kid added to /etc/cron.deny."
check "no jobs, no note" is "$(cron_note_for kid)" ""

# The approved-program store: traversable so each ward reaches their own
# approved/<uid>/, never listable.
check "approved/ is created 0711" grep -qx 'install -d -m 0711 /var/lib/charter/approved' "$HERE/../charter-setup"

echo
if [ "$fails" -ne 0 ]; then echo "$fails check(s) failed"; exit 1; fi
echo "all checks passed"
