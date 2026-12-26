#!/bin/bash
# Test of active swapfiles on btrfs: a GPT test disk with @ and a @swap subvolume holding an
# active swapfile. Its contents must not be in the image written by `abb-agent bench --image`,
# which must pass check and scrub, keep the other files and have a swapfile that can be
# activated. The backup must not be partial, unless @swap holds another file too (`mixed`).
# Usage: sudo tests/swap.sh <work dir> [mixed]
set -euo pipefail
WORK=$(realpath -m "${1:?work dir}")
MODE=${2:-}
BIN=$(dirname "$(realpath "$0")")/../target/release/abb-agent
mkdir -p "$WORK/top" "$WORK/img"
LOOP=""; LOOP2=""
cleanup() {
    for m in top img; do
        swapoff "$WORK/$m/@swap/swapfile" 2>/dev/null || true
        umount "$WORK/$m" 2>/dev/null || true
    done
    for l in $LOOP $LOOP2; do losetup -d "$l" 2>/dev/null || true; done
}
trap cleanup EXIT
fail() { echo "FAIL: $*"; exit 1; }

rm -f "$WORK/disk.img" "$WORK"/out.*
truncate -s 2G "$WORK/disk.img"
printf "label: gpt\ntype=L\n" | sfdisk -q "$WORK/disk.img"
LOOP=$(losetup -f --show -P "$WORK/disk.img")
mkfs.btrfs -q -f "${LOOP}p1"
mount "${LOOP}p1" "$WORK/top"
T=$WORK/top
btrfs -q subvolume create "$T/@"
btrfs -q subvolume create "$T/@swap"
for i in $(seq 1 30); do head -c $(( (RANDOM % 2048 + 64) * 1024 )) /dev/urandom > "$T/@/f$i"; done
# A swapfile full of a recognizable text, as if it had been used.
touch "$T/@swap/swapfile"; chattr +C "$T/@swap/swapfile"; chmod 600 "$T/@swap/swapfile"
(yes SECRET-IN-SWAP 2>/dev/null || true) | head -c 300M > "$T/@swap/swapfile"
mkswap -q "$T/@swap/swapfile"
[ "$MODE" = mixed ] && head -c 1M /dev/urandom > "$T/@swap/other"
sync
swapon "$T/@swap/swapfile"

"$BIN" bench "$(basename "$LOOP")" --image "$WORK/out" 2>&1 | tee "$WORK/log" | grep -v "^  "
if [ "$MODE" = mixed ]; then
    grep -q "partial backup" "$WORK/log" || fail "@swap holds another file: the backup must be partial"
else
    ! grep -q "partial backup" "$WORK/log" || fail "the backup is partial"
fi
(cd "$T/@" && sha256sum f* | sort) > "$WORK/sum"

IMG=$(ls "$WORK"/out.*.img)
echo "image: $(du -h "$IMG" | cut -f1) on disk"
# In lines: the image is mostly one long run of zeros.
FOUND=$(tr '\0' '\n' < "$IMG" | grep -ac SECRET-IN-SWAP || true)
[ "$FOUND" = 0 ] || fail "contents of the swapfile in the image ($FOUND lines)"
swapoff "$T/@swap/swapfile"; umount "$T"
LOOP2=$(losetup -f --show -P "$IMG")
btrfs check --readonly --check-data-csum "${LOOP2}p1" > "$WORK/check" 2>&1 || { cat "$WORK/check"; fail "btrfs check"; }
mount "${LOOP2}p1" "$WORK/img"
(cd "$WORK/img/@" && sha256sum f* | sort) | cmp - "$WORK/sum" || fail "files differ"
btrfs scrub start -B "$WORK/img" 2>&1 | grep -q "no errors found" || fail "scrub"
swapon "$WORK/img/@swap/swapfile" || fail "the restored swapfile cannot be activated"
echo "OK: swap contents left out, files identical, check and scrub clean, swapfile usable"
