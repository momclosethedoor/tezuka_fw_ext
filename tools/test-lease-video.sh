#!/bin/sh
# Exercise the firmware shell functions using a simulated register bank.
set -eu
overlay=board/tezuka/nano/overlay_goofy/usr
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
RUN=$tmp
VIDEO_RUN=$tmp
OK_FILE=$tmp/lease_ok
R_STAT=0x7C46003C
R_CTL=0x7C460038
mkdir "$tmp/zefir"
touch "$tmp/zefir/prepare-r3.sh"
sed -e "s|/usr/libexec/zefir|$tmp/zefir|g" -e "s|/tmp/pl-uart-obs-session|$tmp|g" \
    "$overlay/lib/goofy/video-ready.sh" >"$tmp/ready"
. "$tmp/ready"
sed -n '/^enforce_video() (/ ,/^)/p; /^grant_permission() (/ ,/^)/p' \
    "$overlay/sbin/goofy_lease.sh" >"$tmp/actions"
. "$tmp/actions"
logger() { :; }
devmem() {
    echo "$*" >>"$tmp/access"
    case "$1" in
    0x7C460000) echo 0x6169616D ;;
    0x7C460008) echo "$reset" ;;
    0x7C46003C) echo "$status" ;;
    0x7C460038) echo 0x0000000D ;;
    *) return 1 ;;
    esac
}
# On Linux also verify exclusion with independent flock file descriptions.
if command -v flock >/dev/null; then
    exec 8>"$tmp/owner.lock"
    flock -x 8
    enforce_video
    test ! -e "$tmp/access"
    flock -u 8
    exec 8>"$tmp/decision.lock"
    flock -x 8
    if grant_permission; then exit 1; fi
    test ! -e "$OK_FILE"
    flock -u 8
    grant_permission
    test -e "$OK_FILE"
else
    flock() { return 0; }
fi
reset=0x00000001
status=0xFD5F0000
enforce_video
test ! -e "$tmp/access"
echo PREPARING >"$tmp/phase"
enforce_video
test ! -e "$tmp/access"
echo OBS_READY >"$tmp/phase"
enforce_video
test "$(wc -l <"$tmp/access")" -eq 2
if grep -E '003[Cc]|0038' "$tmp/access"; then exit 1; fi
reset=0x00000000
status=0x00100000
enforce_video
if grep '0038' "$tmp/access"; then exit 1; fi
status=0xFD5F0000
enforce_video
grep -qx '0x7C460038 32 28' "$tmp/access"
# Losing readiness on a subsequent worker tick invalidates previous success.
: >"$tmp/access"
reset=0x00000001
enforce_video
if grep -E '003[Cc]|0038' "$tmp/access"; then exit 1; fi
echo 'Lease startup and video fallback checks passed.'
