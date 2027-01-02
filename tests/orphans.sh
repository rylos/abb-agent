#!/bin/bash
# Offline orphan budget test on a scratch GPT disk. Usage: sudo tests/orphans.sh <work dir>
set -euo pipefail
BIN=$(dirname "$(realpath "$0")")/../target/release/abb-agent
mkdir -p "${1:?work dir}"
WORK=$(mktemp -d "$(realpath "$1")/orphans.XXXXXX")
TOP=$WORK/top
mkdir "$TOP"
LOOP=""
cleanup() {
    exec 9>&-
    if mountpoint -q "$TOP"; then umount "$TOP"; fi
    if [ -n "$LOOP" ]; then losetup -d "$LOOP"; fi
}
trap cleanup EXIT
truncate -s 512M "$WORK/disk.img"
printf 'label: gpt\ntype=L\n' | sfdisk -q "$WORK/disk.img"
LOOP=$(losetup -f --show -P "$WORK/disk.img")
mkfs.btrfs -q "${LOOP}p1"
mount "${LOOP}p1" "$TOP"
btrfs -q subvolume create "$TOP/@"
exec 9>"$TOP/@/held"
head -c 2M /dev/urandom >&9
rm "$TOP/@/held"
btrfs filesystem sync "$TOP"

export ABB_AGENT_CONFIG=$WORK/agent.toml
run() { # limit, mode, log name, expected exit status
    printf '[btrfs]\norphan_capture_limit_mib = %s\norphan_precheck = "%s"\n' "$1" "$2" >"$ABB_AGENT_CONFIG"
    local status=0
    "$BIN" bench "${LOOP##*/}" 9>&- >"$WORK/$3.log" 2>&1 || status=$?
    cat "$WORK/$3.log"
    [ "$status" -eq "$4" ]
    [ ! -e "$TOP/.abb-snapshots" ] || [ -z "$(ls -A "$TOP/.abb-snapshots")" ]
}

run 1 strict strict 1
grep -q 'Btrfs precheck failed.*orphan_capture_limit_mib exceeded' "$WORK/strict.log"
run 1 warn warn 1
grep -q 'warning: Btrfs precheck' "$WORK/warn.log"
grep -q 'orphan_capture_limit_mib exceeded during capture' "$WORK/warn.log"
run 2 strict exact 0
grep -q 'captured 2.0 MiB of deleted files still open' "$WORK/exact.log"
exec 9>&-
btrfs filesystem sync "$TOP"
run 1 strict released 0
grep -q '0 deleted open files' "$WORK/released.log"
echo "OK: strict, warn, exact limit and recovery after close"
