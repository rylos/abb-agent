#!/bin/sh
# Builds the .deb from a directory with the files of the release (static abb-agent and abb-restore,
# units, configuration, README.md, LICENSE), without Debian tools: ar and GNU tar are enough.
#   packaging/deb/build.sh <directory> <version> <output.deb>
# SOURCE_DATE_EPOCH: time given to every file (reproducible package).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
src=$1 version=$2 out=$(realpath -m "$3")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root ctl=$work/control
install -Dm755 "$src/abb-agent" "$root/usr/bin/abb-agent"
install -Dm755 "$src/abb-restore" "$root/usr/bin/abb-restore"
install -Dm644 "$src/abb-agent.service" "$root/usr/lib/systemd/system/abb-agent.service"
install -Dm644 "$src/abb-agent-fixup.service" "$root/usr/lib/systemd/system/abb-agent-fixup.service"
install -Dm644 "$src/abb-agent.tmpfiles" "$root/usr/lib/tmpfiles.d/abb-agent.conf"
# A conffile that never changes, so that dpkg never asks about it (do not edit it).
install -Dm644 "$src/etc-abb-agent.toml" "$root/etc/abb-agent.toml"
install -Dm644 "$src/abb-agent.toml" "$root/usr/share/abb-agent/abb-agent.toml"
install -Dm644 "$src/README.md" "$root/usr/share/doc/abb-agent/README.md"
install -Dm644 "$src/LICENSE" "$root/usr/share/doc/abb-agent/copyright"
mkdir -p "$ctl"
size=$(du -sk --apparent-size "$root" | cut -f1)
sed "s/@VERSION@/$version/; s/@SIZE@/$size/" "$here/control" >"$ctl/control"
echo /etc/abb-agent.toml >"$ctl/conffiles"
install -m755 "$here/postinst" "$here/prerm" "$here/postrm" "$ctl/"
(cd "$root" && find usr -type f | LC_ALL=C sort | xargs md5sum) >"$ctl/md5sums"
pack() { # pack <directory> <archive>: owner, order and times fixed
  find "$1" -type d -exec chmod 755 {} +
  tar -C "$1" --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 --numeric-owner --format=gnu -cf - . | xz -T1 -6 >"$2"
}
pack "$ctl" "$work/control.tar.xz"
pack "$root" "$work/data.tar.xz"
echo 2.0 >"$work/debian-binary"
rm -f "$out"
# D: no times or owners in the archive. The order of the members is part of the format.
(cd "$work" && ar rcD "$out" debian-binary control.tar.xz data.tar.xz)
