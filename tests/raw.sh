#!/bin/bash
# Test of `[raw]` on a scratch GPT disk (loop device): ESP, a LUKS2 partition with a btrfs inside,
# opened and under write load. The LUKS partition is left out unless listed; copied while in use,
# its image must hold no plaintext and open with the passphrase. What btrfs says about it is only
# shown: such a copy is not a point in time.
# Usage: sudo tests/raw.sh <work dir>
# Disks with 4096-byte sectors: sudo SECTOR=4096 tests/raw.sh …
# Needs cryptsetup.
set -euo pipefail
WORK=$(realpath -m "${1:?work dir}")
BIN=$(dirname "$(realpath "$0")")/../target/release/abb-agent
export ABB_AGENT_CONFIG="$WORK/config.toml"
mkdir -p "$WORK/top"
LOOP=""; IMG=""; WRITER=""; FAILED=0
closed() { for d in "$@"; do [ ! -e "/dev/mapper/$d" ] || cryptsetup close "$d"; done; }
stop_writer() {
    [ -n "$WRITER" ] || return 0
    kill -STOP "$WRITER"; pkill -P "$WRITER" || true; kill -9 "$WRITER"; wait "$WRITER" 2>/dev/null || true; WRITER=""; sleep 0.5
}
close_image() {
    closed abbraw-img
    [ -z "$IMG" ] || losetup -d "$IMG"
    IMG=""; rm -f "$WORK"/out.*
}
cleanup() {
    stop_writer; close_image
    ! mountpoint -q "$WORK/top" || umount "$WORK/top"
    closed abbraw-crypt
    [ -z "$LOOP" ] || losetup -d "$LOOP"
    LOOP=""; rm -f "$WORK/disk.img"
}
trap cleanup EXIT
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; FAILED=1; fi; }
config() { printf '[raw]\n%s\n' "$1" > "$ABB_AGENT_CONFIG"; }
bench() { "$BIN" bench "$(basename "$LOOP")" --image "$WORK/out" > "$WORK/log" 2>&1; }

rm -f "$WORK"/disk.img "$WORK"/out.*
truncate -s 800M "$WORK/disk.img"
LOOP=$(losetup -f --show -P -b "${SECTOR:-512}" "$WORK/disk.img")
printf "label: gpt\nsize=64M, type=U\nsize=700M, type=L\n" | sfdisk -q "$LOOP"
udevadm settle
PART=${LOOP}p2
mkfs.vfat -F32 "${LOOP}p1" >/dev/null
printf passphrase > "$WORK/pass"
cryptsetup luksFormat --batch-mode --type luks2 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file "$WORK/pass" "$PART"
cryptsetup open --key-file "$WORK/pass" "$PART" abbraw-crypt
mkfs.btrfs -q /dev/mapper/abbraw-crypt
mount /dev/mapper/abbraw-crypt "$WORK/top"
mkdir "$WORK/top/data"
for i in $(seq 1 60); do head -c 4M /dev/urandom > "$WORK/top/data/f$i"; done
yes PLAINTEXT-MARKER 2>/dev/null | head -c 1M > "$WORK/top/marker" || true
sync
( n=0; while true; do n=$((n+1)); head -c 300K /dev/urandom > "$WORK/top/w$((n % 40))"; sync -f "$WORK/top"; sleep 0.05; done ) &
WRITER=$!

echo "== not listed"
config ''; r=0; bench || r=1; ok $r "backup without the partition"
r=0; grep -q "p2: excluded (crypto_LUKS)" "$WORK/log" || r=1; ok $r "the partition is left out, as before"
rm -f "$WORK"/out.*

echo "== in use"
config "in_use = [\"$PART\"]"; r=0; bench || r=1; ok $r "copied"
r=0; grep -q "p2: crypto_LUKS, copied raw while in use: not a point in time.*: partial backup" "$WORK/log" || r=1; ok $r "the log says that it is not a point in time, and partial"
r=0; ! grep -aq PLAINTEXT-MARKER "$WORK"/out.*.img || r=1; ok $r "no plaintext in the image"
IMG=$(losetup -f --show -r -P -b "${SECTOR:-512}" "$WORK"/out.*.img); udevadm settle
r=0; cryptsetup open --readonly --key-file "$WORK/pass" "${IMG}p2" abbraw-img || r=1; ok $r "the image opens with the passphrase"
if btrfs check --readonly --check-data-csum /dev/mapper/abbraw-img >/dev/null 2>&1; then echo "     btrfs check: clean this time"; else echo "     btrfs check: errors, as can happen"; fi
close_image

cleanup; trap - EXIT
r=0; ! ls /dev/mapper | grep -q abbraw || r=1; ok $r "nothing left behind"
[ $FAILED = 0 ] && echo "all as expected" || { echo "FAILED"; exit 1; }
