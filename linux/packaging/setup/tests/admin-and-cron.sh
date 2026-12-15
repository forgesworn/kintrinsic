#!/usr/bin/env bash
# Tests for charter-setup's usable-administrator check and cron/at guard.
# No root, no real system files: everything runs against a fixture root
# (CHARTER_SETUP_ROOT). Run: bash linux/packaging/setup/tests/admin-and-cron.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export CHARTER_SETUP_ROOT="$WORK"
export CHARTER_SETUP_TODAY=20000
# shellcheck source=../charter-setup
source "$HERE/../charter-setup"
SETUP_ROOT="$WORK"

fails=0
check() { # <description> <command...>
    local d="$1"; shift
    if "$@"; then echo "ok   - $d"; else echo "FAIL - $d"; fails=$((fails + 1)); fi
}
admins() { usable_other_admins "$1" | tr '\n' ' ' | sed 's/ $//'; }
is() { [ "$1" = "$2" ]; }

mkdir -p "$WORK/etc"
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
unset -f id gpasswd groupdel

echo
if [ "$fails" -ne 0 ]; then echo "$fails check(s) failed"; exit 1; fi
echo "all checks passed"
