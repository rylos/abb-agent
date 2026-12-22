#!/bin/bash
# Test of `[raw]` on a scratch GPT disk (loop device): ESP, a LUKS2 partition with a btrfs inside,
# opened and under write load, and a second LUKS partition. The LUKS partition is left out unless
# listed; copied while in use its image must open with the passphrase (what btrfs says about it is
# only shown: such a copy is not a point in time); copied from a device-mapper snapshot it must be
# clean and hold the data of that moment, also when the snapshot leaves out the LUKS header.
# Devices that are not a snapshot of the partition, or that ran out of room, must fail.
# Usage: sudo tests/raw.sh <work dir>
# Disks with 4096-byte sectors: sudo SECTOR=4096 tests/raw.sh …
# Needs cryptsetup and dmsetup.
set -euo pipefail
WORK=$(realpath -m "${1:?work dir}")
BIN=$(dirname "$(realpath "$0")")/../target/release/abb-agent
export ABB_AGENT_CONFIG="$WORK/config.toml"
mkdir -p "$WORK/top" "$WORK/img"
LOOP=""; COW=""; IMG=""; WRITER=""; FAILED=0
gone() { for d in "$@"; do ! dmsetup info "$d" >/dev/null 2>&1 || dmsetup remove --retry "$d"; done; }
stop_writer() {
    [ -n "$WRITER" ] || return 0
    kill -STOP "$WRITER"; pkill -P "$WRITER" || true; kill -9 "$WRITER"; wait "$WRITER" 2>/dev/null || true; WRITER=""; sleep 0.5
}
close_image() {
    ! mountpoint -q "$WORK/img" || umount "$WORK/img"
    gone abbraw-img
    [ -z "$IMG" ] || losetup -d "$IMG"
    IMG=""; rm -f "$WORK"/out.*
}
cleanup() {
    stop_writer; close_image
    ! mountpoint -q "$WORK/top" || umount "$WORK/top"
    gone abbraw-crypt abbraw-end abbraw-snap abbraw-base abbraw-real abbraw-cow
    [ -z "$COW" ] || losetup -d "$COW"
    [ -z "$LOOP" ] || losetup -d "$LOOP"
    rm -f "$WORK/disk.img" "$WORK/cow.img"
}
trap cleanup EXIT
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; FAILED=1; fi; }
config() { printf '[raw]\n%s\n' "$1" > "$ABB_AGENT_CONFIG"; }
bench() { "$BIN" bench "$(basename "$LOOP")" --image "$WORK/out" > "$WORK/log" 2>&1; }
number() { cat "/sys/class/block/$(basename "$(realpath "$1")")/dev"; }

rm -f "$WORK"/disk.img "$WORK"/cow.img "$WORK"/out.*
truncate -s 1500M "$WORK/disk.img"; truncate -s 700M "$WORK/cow.img"
LOOP=$(losetup -f --show -P -b "${SECTOR:-512}" "$WORK/disk.img"); COW=$(losetup -f --show "$WORK/cow.img")
printf "label: gpt\nsize=64M, type=U\nsize=700M, type=L\nsize=700M, type=L\n" | sfdisk -q "$LOOP"
udevadm settle
PART=${LOOP}p2
mkfs.vfat -F32 "${LOOP}p1" >/dev/null
printf passphrase > "$WORK/pass"
luks() { cryptsetup luksFormat --batch-mode --type luks2 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file "$WORK/pass" "$1"; }
luks "$PART"; luks "${LOOP}p3"
# The volume is opened through a layer over the partition, which can then be snapshotted.
N=$(blockdev --getsz "$PART")
dmsetup create abbraw-real --table "0 $N linear $(number "$PART") 0"
dmsetup create abbraw-base --table "0 $N linear $(number "$PART") 0"
cryptsetup open --key-file "$WORK/pass" /dev/mapper/abbraw-base abbraw-crypt
mkfs.btrfs -q /dev/mapper/abbraw-crypt
mount /dev/mapper/abbraw-crypt "$WORK/top"
mkdir "$WORK/top/data"
for i in $(seq 1 60); do head -c 4M /dev/urandom > "$WORK/top/data/f$i"; done
(cd "$WORK/top/data" && sha256sum f*) > "$WORK/sums"
yes PLAINTEXT-MARKER 2>/dev/null | head -c 1M > "$WORK/top/marker" || true
sync
( n=0; while true; do n=$((n+1)); head -c 300K /dev/urandom > "$WORK/top/w$((n % 40))"; sync -f "$WORK/top"; sleep 0.05; done ) &
WRITER=$!

snapshot() { # snapshot <MiB of room>
    dmsetup create abbraw-snap --notable
    dmsetup create abbraw-cow --table "0 $(($1 * 2048)) linear $(number "$COW") 0"
    dd if=/dev/zero of=/dev/mapper/abbraw-cow bs=4096 count=1 oflag=direct status=none
    dmsetup load abbraw-snap --table "0 $N snapshot $(number /dev/mapper/abbraw-real) $(number /dev/mapper/abbraw-cow) N 8"
    dmsetup load abbraw-base --table "0 $N snapshot-origin $(number /dev/mapper/abbraw-real)"
    dmsetup suspend abbraw-base; dmsetup resume abbraw-snap; dmsetup resume abbraw-base
}
unsnapshot() {
    dmsetup load abbraw-base --table "0 $N linear $(number "$PART") 0"
    dmsetup suspend abbraw-base; dmsetup resume abbraw-base
    gone abbraw-end abbraw-snap abbraw-cow
}
open_image() {
    IMG=$(losetup -f --show -r -P -b "${SECTOR:-512}" "$WORK"/out.*.img); udevadm settle
    cryptsetup open --readonly --key-file "$WORK/pass" "${IMG}p2" abbraw-img
}
refused() { # refused <what> <reason expected>
    if bench; then ok 1 "refused: $1"; elif grep -q "$2" "$WORK/log"; then ok 0 "refused: $1"; else ok 1 "refused: $1 (another reason)"; tail -2 "$WORK/log"; fi
    rm -f "$WORK"/out.*
}

echo "== not listed"
config ''; r=0; bench || r=1; ok $r "backup without the partition"
r=0; grep -q "p2: excluded (crypto_LUKS)" "$WORK/log" || r=1; ok $r "the partition is left out, as before"
rm -f "$WORK"/out.*

echo "== in use, no snapshot"
config "in_use = [\"$PART\"]"; r=0; bench || r=1; ok $r "copied"
r=0; grep -q "p2: crypto_LUKS, copied raw while in use: not a point in time" "$WORK/log" || r=1; ok $r "the log says that it is not a point in time"
r=0; ! grep -aq PLAINTEXT-MARKER "$WORK"/out.*.img || r=1; ok $r "no plaintext in the image"
r=0; open_image || r=1; ok $r "the image opens with the passphrase"
if btrfs check --readonly --check-data-csum /dev/mapper/abbraw-img >/dev/null 2>&1; then echo "     btrfs check: clean this time"; else echo "     btrfs check: errors, as can happen"; fi
close_image

echo "== from a snapshot"
for device in snap end; do
    echo before > "$WORK/top/mark-$device"; sync -f "$WORK/top"
    snapshot 600
    echo after > "$WORK/top/late-$device"; sync -f "$WORK/top"
    # Without the 16 MiB of the header.
    [ $device = snap ] || dmsetup create abbraw-end --table "0 $((N - 32768)) linear $(number /dev/mapper/abbraw-snap) 32768"
    config "snapshots = { \"$PART\" = \"/dev/mapper/abbraw-$device\" }"
    r=0; bench || r=1; ok $r "copied ($device)"; grep "crypto_LUKS, copied raw" "$WORK/log" | sed 's/^/     /'
    unsnapshot
    r=0; open_image || r=1; ok $r "the image opens with the passphrase"
    r=0; btrfs check --readonly --check-data-csum /dev/mapper/abbraw-img >/dev/null 2>&1 || r=1; ok $r "btrfs check, data included"
    if [ $device = end ]; then
        # The image has the UUID of the running filesystem: mounted once that one is not.
        stop_writer; umount "$WORK/top"; cryptsetup close abbraw-crypt
        mount -o ro /dev/mapper/abbraw-img "$WORK/img"
        r=0; { [ -e "$WORK/img/mark-end" ] && [ ! -e "$WORK/img/late-end" ]; } || r=1; ok $r "the data is of the moment of the snapshot"
        r=0; (cd "$WORK/img/data" && sha256sum -c --quiet "$WORK/sums") || r=1; ok $r "files identical"
    fi
    close_image
done
cryptsetup open --key-file "$WORK/pass" /dev/mapper/abbraw-base abbraw-crypt; mount /dev/mapper/abbraw-crypt "$WORK/top"

echo "== not a snapshot of the partition"
dev() { config "snapshots = { \"$PART\" = \"$1\" }"; }
dev /dev/mapper/abbraw-none;  refused "missing" "did the \[hooks\] on_start command make it"
dev "$PART";                  refused "the partition itself" "it is the partition itself"
dev "${LOOP}p3";              refused "another partition" "is not built on this partition"
dev "$WORK/sums";             refused "a file" "not a block device"
dev /dev/mapper/abbraw-crypt; refused "the opened volume (plaintext)" "it does not show this partition's data"
dmsetup create abbraw-end --table "0 $((N - 34816)) linear $(number /dev/mapper/abbraw-real) 32768"
dev /dev/mapper/abbraw-end;   refused "the wrong offset" "it does not show this partition's data"
gone abbraw-end

echo "== a snapshot that runs out of room"
snapshot 8
head -c 40M /dev/urandom > "$WORK/top/burst"; sync -f "$WORK/top"
dev /dev/mapper/abbraw-snap;  refused "overflowed" "Input/output error"
unsnapshot

cleanup; trap - EXIT
r=0; ! dmsetup ls | grep abbraw || r=1; ok $r "nothing left behind"
[ $FAILED = 0 ] && echo "all as expected" || { echo "FAILED"; exit 1; }
