#!/bin/sh
set -eu

payload=${1:-/usr/libexec/zefir}
storage=${2:-/mnt/jffs2}
seed=$payload/fastlock-seed.json
destination=$storage/zefir/fastlock-defaults.json

[ -f "$seed" ] || exit 0
if [ -e "$destination" ] || [ -L "$destination" ]; then
    exit 0
fi
if [ "$storage" = /mnt/jffs2 ]; then
    awk '$2 == "/mnt/jffs2" && $3 == "jffs2" { found=1 } END { exit !found }' /proc/mounts
fi

(cd "$payload" && sha256sum -c fastlock-seed.sha256 >/dev/null)
board_id=$(cat "$storage/serial.txt")
test -n "$board_id"
seed_board=$(jq -er '.bank | select(.format == 1) | .conditions.radio.board_id' "$seed")
if [ "$seed_board" != "$board_id" ]; then
    echo "ZEFIR: embedded fastlock calibration is for a different board"
    exit 0
fi

umask 077
mkdir -p "$storage/zefir"
scratch=$(mktemp "$storage/zefir/.fastlock-seed.XXXXXX")
trap 'rm -f "$scratch"' EXIT
cat "$seed" >"$scratch"
sync
if ! ln "$scratch" "$destination"; then
    test -e "$destination" || test -L "$destination"
    exit 0
fi
sync
echo "ZEFIR: installed embedded default fastlock calibration"
