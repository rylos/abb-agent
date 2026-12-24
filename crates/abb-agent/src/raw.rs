//! Partitions copied byte for byte because the user lists them (`[raw]` in the configuration):
//! LUKS, LVM and anything else the agent does not read, which it otherwise leaves out.
//!
//! They go through the same path as the EFI system partition: raw areas of the disk image, of
//! which an incremental sends the pieces whose digest changed. Nothing here knows what is inside.
//!
//! - `in_use`: read from the disk while the system may be writing to it. The copy is not a point
//!   in time and cannot be verified: that is the user's choice, and each run says it.
//! - `snapshots`: read from a point-in-time device that something outside the agent (the
//!   `[hooks] on_start` command) makes. Whatever can be checked about it is checked before
//!   anything is read, and any doubt fails the backup.

use crate::backup::{Interval, Skip, Source, unreadable};
use crate::config::{self, Raw};
use crate::disk::{self, Disk, Fs, Partition};
use abb_proto::transport::{Error, Result};
use btrfs_image::device::Device;
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

/// A snapshot older than this when the backup starts is a leftover of an earlier run. Only a
/// hint: the age is that of the device node, which udev can refresh.
const MAX_AGE_SECS: u64 = 30 * 60;
/// Longest LUKS header read from the partition itself (16 MiB by default).
const MAX_HEADER: u64 = 256 << 20;
const SYS_BLOCK: &str = "/sys/class/block";
const BLOCK: usize = 4096;

/// Kernel name of the partition an entry of `[raw]` names: a path (/dev/disk/by-partuuid/…)
/// resolved to its device, or the kernel name itself.
fn kernel_name(entry: &str) -> Option<String> {
    if entry.starts_with('/') {
        Some(std::fs::canonicalize(entry).ok()?.file_name()?.to_string_lossy().into_owned())
    } else {
        Some(entry.to_string())
    }
}

/// The snapshot devices `cfg` gives for partition `name` (more than one is a mistake).
fn snapshots_of<'a>(cfg: &'a Raw, name: &str) -> Vec<&'a str> {
    cfg.snapshots.iter().filter(|(k, _)| kernel_name(k).as_deref() == Some(name)).map(|(_, v)| v.as_str()).collect()
}

fn listed(cfg: &Raw, name: &str) -> bool {
    cfg.in_use.iter().any(|e| kernel_name(e).as_deref() == Some(name)) || !snapshots_of(cfg, name).is_empty()
}

/// The interval is copied raw only because `[raw]` lists its partition: the agent would leave it
/// out otherwise.
pub fn requested(i: &Interval) -> bool {
    i.source == Source::Raw && i.part.as_ref().is_some_and(|p| !matches!(p.fs, Fs::None | Fs::Vfat) || unreadable(p).is_some())
}

/// Turns the partitions left out as unsupported into raw copies if `[raw]` lists them.
/// The others keep their usual handling: an entry it makes useless is logged. True if the task's
/// source type leaves a listed partition out: the backup misses something the user asked for.
pub fn apply(intervals: &mut [Interval]) -> bool {
    apply_with(&config::get().raw, intervals)
}

fn apply_with(cfg: &Raw, intervals: &mut [Interval]) -> bool {
    let mut missed = false;
    for i in intervals {
        let Some(p) = i.part.as_ref().filter(|p| listed(cfg, &p.name)) else { continue };
        let why = match i.source {
            Source::Excluded(Skip::Unsupported) => {
                (i.kind, i.source) = (2, Source::Raw);
                continue;
            }
            Source::Excluded(Skip::NotSelected) => {
                missed = true;
                "left out by the task's source type: partial backup"
            }
            Source::Excluded(Skip::Swap) => "swap is never copied",
            Source::Vol(_) => "the agent reads this filesystem itself",
            Source::Raw if !snapshots_of(cfg, &p.name).is_empty() => "it is copied as it is anyway, without its snapshot",
            Source::Raw => continue,
        };
        eprintln!("/dev/{}: listed in [raw], but {why}", p.name);
    }
    missed
}

/// The entries of `[raw]` that name no partition of `disks`, the disks looked at.
pub fn missing(disks: &[Disk]) -> Vec<&'static str> {
    missing_with(&config::get().raw, disks)
}

fn missing_with<'a>(cfg: &'a Raw, disks: &[Disk]) -> Vec<&'a str> {
    let known = |e: &str| kernel_name(e).is_some_and(|n| disks.iter().any(|d| d.partitions.iter().any(|p| p.name == n)));
    cfg.in_use.iter().chain(cfg.snapshots.keys()).map(String::as_str).filter(|e| !known(e)).collect()
}

/// A disk to read, with the areas that come from a snapshot device instead.
pub struct Reader {
    disk: Device,
    snapshots: Vec<Snapshot>,
}

struct Snapshot {
    /// The disk bytes `[start, end)` are those of the device, from its beginning.
    start: u64,
    end: u64,
    dev: Device,
    path: PathBuf,
}

#[cfg(test)]
impl From<Device> for Reader {
    fn from(disk: Device) -> Reader {
        Reader { disk, snapshots: Vec::new() }
    }
}

impl Reader {
    /// Reads `buf.len()` bytes at `offset` of the disk.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let end = offset + buf.len() as u64;
        let mut pos = offset;
        while pos < end {
            let snapshot = self.snapshots.iter().find(|s| s.start <= pos && pos < s.end);
            let stop = match snapshot {
                Some(s) => s.end,
                None => self.snapshots.iter().map(|s| s.start).filter(|&s| s > pos).min().unwrap_or(end),
            }
            .min(end);
            let part = &mut buf[(pos - offset) as usize..(stop - offset) as usize];
            match snapshot {
                // A snapshot that ran out of room fails here.
                Some(s) => s.dev.read_exact_at(part, pos - s.start).map_err(|e| std::io::Error::other(format!("snapshot {}: {e}", s.path.display())))?,
                None => self.disk.read_exact_at(part, pos)?,
            }
            pos = stop;
        }
        Ok(())
    }
}

/// Opens the disks, and the snapshots of the partitions copied from one. A snapshot that is
/// missing or not what it should be fails the backup: reading the partition instead would not
/// be what the user asked for, and leaving it out would lose it.
pub fn open(disks: &[(Disk, Vec<Interval>)]) -> Result<Vec<Reader>> {
    let cfg = &config::get().raw;
    let mut out = Vec::new();
    for (d, intervals) in disks {
        let mut r = Reader { disk: Device::open(&d.device())?, snapshots: Vec::new() };
        for p in intervals.iter().filter(|i| requested(i)).filter_map(|i| i.part.as_ref()) {
            let fs = if p.fs.name().is_empty() { "unknown filesystem" } else { p.fs.name() };
            let (mark, how) = match from(cfg, &p.name)?[..] {
                [] if !p.in_use() => (crate::ui::Mark::Ok, "copied raw".to_string()),
                [] => (crate::ui::Mark::Warn, "copied raw while in use: not a point in time".to_string()),
                [path] => {
                    let s = open_snapshot(&r.disk, p, Path::new(path)).map_err(|e| Error::Protocol(format!("/dev/{}: snapshot {path}: {e}", p.name)))?;
                    let head = s.start - p.offset;
                    r.snapshots.push(s);
                    let head = if head > 0 { format!(" (its first {} from the partition)", crate::ui::size(head)) } else { String::new() };
                    (crate::ui::Mark::Ok, format!("copied raw from {path}{head}"))
                }
                _ => return Err(Error::Protocol(format!("/dev/{}: more than one snapshot in [raw]", p.name))),
            };
            eprintln!("/dev/{}: {fs}, {how}", p.name);
            crate::ui::step(mark, &format!("/dev/{}  {fs} · {how}", p.name));
        }
        out.push(r);
    }
    Ok(out)
}

/// The snapshots to read partition `name` from: none if it is in `in_use`. An entry that no longer
/// leads to it (a link that moved since the disks were scanned) must not turn into a copy in use.
fn from<'a>(cfg: &'a Raw, name: &str) -> Result<Vec<&'a str>> {
    let snapshots = snapshots_of(cfg, name);
    if snapshots.is_empty() && !listed(cfg, name) {
        return Err(Error::Protocol(format!("/dev/{name}: its entry in [raw] no longer leads to it")));
    }
    Ok(snapshots)
}

/// Checks that `path` can be a snapshot of partition `p` of `disk`, and opens it. What cannot be
/// checked is that it is one: a plain mapping of the partition looks the same.
fn open_snapshot(disk: &Device, p: &Partition, path: &Path) -> std::result::Result<Snapshot, String> {
    if crate::hooks::start_failed() {
        return Err("the [hooks] on_start command failed: it may be an old one".into());
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("{e} (did the [hooks] on_start command make it?)"))?;
    if !meta.file_type().is_block_device() {
        return Err("not a block device".into());
    }
    let sys = format!("/sys/dev/block/{}:{}", libc::major(meta.rdev()), libc::minor(meta.rdev()));
    let name = std::fs::canonicalize(sys).ok().and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned())).ok_or("not in /sys/dev/block")?;
    if name == p.name {
        return Err("it is the partition itself".into());
    }
    let mut below = Vec::new();
    partitions_below(Path::new(SYS_BLOCK), &name, &mut below, 0);
    if !below.contains(&p.name) {
        return Err(format!("{name} is not built on this partition"));
    }
    let age = crate::host::now().saturating_sub(meta.ctime().max(0) as u64);
    if age > MAX_AGE_SECS {
        return Err(format!("made {} min ago, not for this backup", age / 60));
    }
    let size = std::fs::File::open(path).and_then(|mut f| f.seek(SeekFrom::End(0))).map_err(|e| e.to_string())?;
    let head = head(p, size)?;
    let dev = Device::open(path).map_err(|e| e.to_string())?;
    let (same, different) =
        compare(size, |b, o| disk.read_exact_at(b, p.offset + head + o), |b, o| dev.read_exact_at(b, o)).map_err(|e| e.to_string())?;
    same_data(same, different)?;
    Ok(Snapshot { start: p.offset + head, end: p.offset + p.length, dev, path: path.into() })
}

/// Bytes at the start of partition `p` that a snapshot of `size` bytes leaves out. Only a LUKS
/// header may be: it changes when keys are added or removed, not when data is written. The start
/// of anything else would be of another moment than the rest.
fn head(p: &Partition, size: u64) -> std::result::Result<u64, String> {
    match p.length.checked_sub(size) {
        Some(0) => Ok(0),
        Some(head) if p.fs == Fs::Luks && head <= MAX_HEADER && head.is_multiple_of(BLOCK as u64) => Ok(head),
        _ => Err(format!("{size} bytes, but the partition has {}", p.length)),
    }
}

/// Compares blocks of the partition with those of its snapshot, `len` bytes each: the first ones
/// and others spread over them. Returns how many are the same and how many are not. Blocks
/// blank on both sides (never written) say nothing and are not counted.
fn compare(
    len: u64,
    partition: impl Fn(&mut [u8], u64) -> std::io::Result<()>,
    snapshot: impl Fn(&mut [u8], u64) -> std::io::Result<()>,
) -> std::io::Result<(u32, u32)> {
    const FIRST: u64 = 32;
    const MOST: u64 = 1024;
    const ENOUGH: u32 = 128;
    let blank = |b: &[u8]| b.iter().all(|x| *x == b[0]);
    let blocks = len / BLOCK as u64;
    let (mut a, mut b) = (vec![0u8; BLOCK], vec![0u8; BLOCK]);
    let (mut same, mut different) = (0, 0);
    let mut spread = 1u64;
    for n in 0..MOST.min(blocks) {
        let block = if n < FIRST {
            n
        } else {
            spread = spread.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (spread >> 16) % blocks
        };
        partition(&mut a, block * BLOCK as u64)?;
        snapshot(&mut b, block * BLOCK as u64)?;
        if a != b {
            different += 1;
        } else if !blank(&a) {
            same += 1;
        }
        if n >= FIRST && same + different >= ENOUGH {
            break;
        }
    }
    Ok((same, different))
}

/// Whether [`compare`] found the partition's data. What was written since the snapshot was made
/// differs, so a few blocks in common are enough; the opened LUKS volume, which would send
/// plaintext, or a device at another offset has none.
fn same_data(same: u32, different: u32) -> std::result::Result<(), String> {
    if same == 0 && different == 0 {
        return Err("only blank blocks: cannot tell whether it is a snapshot of this partition".into());
    }
    if same * 10 < same + different {
        return Err("it does not show this partition's data (an opened LUKS volume, or another device?)".into());
    }
    Ok(())
}

/// Partitions under block device `name` (itself, if it is one), through the devices it is built
/// on. `sys` is /sys/class/block.
fn partitions_below(sys: &Path, name: &str, out: &mut Vec<String>, depth: u8) {
    if sys.join(name).join("partition").exists() {
        if !out.iter().any(|o| o == name) {
            out.push(name.to_string());
        }
        return;
    }
    if depth > 8 {
        return;
    }
    let Ok(dir) = std::fs::read_dir(sys.join(name).join("slaves")) else { return };
    for e in dir.filter_map(|e| e.ok()) {
        partitions_below(sys, &e.file_name().to_string_lossy(), out, depth + 1);
    }
}

/// The devices of the btrfs that `name` belongs to, or `name` alone. `sys` is /sys/fs/btrfs.
fn with_btrfs_siblings(sys: &Path, name: &str) -> Vec<String> {
    for fs in std::fs::read_dir(sys).into_iter().flatten().filter_map(|e| e.ok()) {
        let Ok(dir) = std::fs::read_dir(fs.path().join("devices")) else { continue };
        let devices: Vec<String> = dir.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        if devices.iter().any(|d| d == name) {
            return devices;
        }
    }
    vec![name.to_string()]
}

/// Partitions that hold the filesystem of mount `m`.
fn partitions_of(m: &disk::Mount) -> Vec<String> {
    let mut out = Vec::new();
    // By device number, or by source for btrfs, as `disk::system_disk`.
    let dev = std::fs::canonicalize(Path::new("/sys/dev/block").join(&m.dev)).ok();
    let Some(dev) = dev.or_else(|| std::fs::canonicalize(&m.source).ok().filter(|p| p.starts_with("/dev"))) else { return out };
    let name = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
    for n in with_btrfs_siblings(Path::new("/sys/fs/btrfs"), &name) {
        partitions_below(Path::new(SYS_BLOCK), &n, &mut out, 0);
    }
    out
}

/// The system is on this partition: `/`, or what [`mark_system`] noted.
pub fn holds_system(p: &Partition) -> bool {
    p.mounts.iter().any(|m| m == "/") || (p.mount_path.is_empty() && !p.mounts.is_empty())
}

/// Takes the partitions copied raw because of `[raw]` out of the spec's mount map (by mount
/// path): the server fails a version with a volume it cannot mount, and it may not be able to
/// mount what the agent does not read or was copied while in use.
pub fn withhold(mount_map: &mut serde_json::Map<String, serde_json::Value>, disks: &[(Disk, Vec<Interval>)]) {
    for p in disks.iter().flat_map(|(_, iv)| iv).filter(|i| requested(i)).filter_map(|i| i.part.as_ref()) {
        mount_map.remove(&p.mount_path);
    }
}

/// A partition that holds `/` or `/boot` through other devices (LUKS, LVM) has no mount point of
/// its own: notes them among its mounts, so that a version is described as bootable if, and only
/// if, all of the system is in it. Its main mount path stays empty.
pub fn mark_system(disks: &mut [(Disk, Vec<Interval>)]) {
    if !disks.iter().any(|(_, iv)| iv.iter().any(requested)) {
        return;
    }
    for m in disk::mounts().unwrap_or_default() {
        if m.target == "/" || m.target == "/boot" || m.target.starts_with("/boot/") || m.target == "/efi" {
            mark(disks, &m.target, &partitions_of(&m));
        }
    }
}

/// [`mark_system`] for the mount at `target`, on the partitions `on`. Nothing is noted if some
/// are not on these disks: the system is not whole.
fn mark(disks: &mut [(Disk, Vec<Interval>)], target: &str, on: &[String]) {
    if !on.iter().all(|n| disks.iter().any(|(d, _)| d.partitions.iter().any(|p| p.name == *n))) {
        return;
    }
    for (d, iv) in disks {
        for p in d.partitions.iter_mut().chain(iv.iter_mut().filter_map(|i| i.part.as_mut())).filter(|p| on.contains(&p.name)) {
            if !p.mounts.iter().any(|m| m == target) {
                p.mounts.push(target.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn part(name: &str, number: u32, fs: Fs, busy: bool) -> Partition {
        Partition {
            name: name.into(),
            number,
            offset: u64::from(number) * MIB,
            length: MIB,
            type_guid: String::new(),
            fs,
            fs_uuid: String::new(),
            mount_path: String::new(),
            mounts: vec![],
            read_only: true,
            busy,
        }
    }

    fn interval(p: &Partition, source: Source) -> Interval {
        let kind = if matches!(source, Source::Excluded(_)) { 5 } else { 2 };
        Interval { start: p.offset, end: p.offset + p.length, kind, part: Some(p.clone()), source }
    }

    fn disk(name: &str, parts: Vec<(Partition, Source)>) -> (Disk, Vec<Interval>) {
        let iv = parts.iter().map(|(p, s)| interval(p, *s)).collect();
        let partitions = parts.into_iter().map(|(p, _)| p).collect();
        (Disk { name: name.into(), image: name.into(), size: 64 * MIB, sector_size: 512, layout: "GPT".into(), partitions }, iv)
    }

    fn cfg(in_use: &[&str], snapshots: &[(&str, &str)]) -> Raw {
        Raw {
            in_use: in_use.iter().map(|s| s.to_string()).collect(),
            snapshots: snapshots.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    /// A directory of its own for test `name`.
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("abb-raw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_what_would_be_left_out_is_copied() {
        let unsupported = Source::Excluded(Skip::Unsupported);
        let sources = [
            (part("zzsda1", 1, Fs::Vfat, false), Source::Raw),
            (part("zzsda2", 2, Fs::Luks, true), unsupported),
            (part("zzsda3", 3, Fs::Btrfs, false), Source::Vol(0)),
            (part("zzsda4", 4, Fs::Swap, false), Source::Excluded(Skip::Swap)),
            (part("zzsda5", 5, Fs::Lvm, true), Source::Excluded(Skip::NotSelected)),
            (part("zzsda6", 6, Fs::Luks, true), unsupported),
            (part("zzsda7", 7, Fs::None, true), unsupported),
        ];
        let run = |cfg: &Raw| {
            let (_, mut iv) = disk("zzsda", sources.to_vec());
            (apply_with(cfg, &mut iv), iv)
        };
        // Nothing listed: nothing changes.
        let (missed, iv) = run(&Raw::default());
        assert!(!missed && iv.iter().zip(&sources).all(|(i, (_, s))| i.source == *s) && !iv.iter().any(requested));
        let (missed, iv) = run(&cfg(&["zzsda1", "zzsda2", "zzsda3", "zzsda4", "zzsda5"], &[("zzsda7", "/dev/zz")]));
        let raw: Vec<bool> = iv.iter().map(requested).collect();
        assert_eq!(raw, [false, true, false, false, false, false, true]);
        // Only a partition that the source type leaves out is missed.
        assert!(missed && !run(&cfg(&["zzsda2", "zzsda3", "zzsda4"], &[])).0);
        assert_eq!(iv.iter().map(|i| i.kind).collect::<Vec<_>>(), [2, 2, 2, 5, 5, 5, 2]);
        assert_eq!((iv[2].source, iv[4].source, iv[5].source), (Source::Vol(0), Source::Excluded(Skip::NotSelected), unsupported));
    }

    #[test]
    fn entries_are_resolved_and_the_unknown_ones_reported() {
        let d = dir("names");
        std::fs::write(d.join("zzsda2"), "").unwrap();
        std::os::unix::fs::symlink("zzsda2", d.join("by-partuuid")).unwrap();
        let link = d.join("by-partuuid").to_string_lossy().into_owned();
        let c = cfg(&[&link, "/nonexistent/zzsda1", "zzsda9"], &[("zzsda1", "/dev/zz")]);
        assert!(listed(&c, "zzsda2") && listed(&c, "zzsda1") && !listed(&c, "zzsda3"));
        assert_eq!(snapshots_of(&c, "zzsda1"), ["/dev/zz"]);
        assert!(snapshots_of(&c, "zzsda2").is_empty());
        let (known, _) = disk("zzsda", vec![(part("zzsda1", 1, Fs::Luks, true), Source::Raw), (part("zzsda2", 2, Fs::Luks, true), Source::Raw)]);
        assert_eq!(missing_with(&c, &[known]), ["/nonexistent/zzsda1", "zzsda9"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reads_come_from_the_snapshots_where_there_are() {
        let d = dir("reader");
        // Byte n of the disk is 1; the snapshots hold 2 and 3.
        let file = |name: &str, byte: u8, len: u64| {
            let path = d.join(name);
            std::fs::write(&path, vec![byte; len as usize]).unwrap();
            path
        };
        let paths = [file("disk", 1, MIB), file("a", 2, 65536), file("b", 3, 32768 - 512)];
        let open = |p: &Path| match Device::open(p) {
            Ok(d) => Some(d),
            // No O_DIRECT on this filesystem.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => None,
            Err(e) => panic!("{e}"),
        };
        let [Some(disk), Some(a), Some(b)] = [open(&paths[0]), open(&paths[1]), open(&paths[2])] else { return };
        let snapshot = |start: u64, len: u64, dev, n: usize| Snapshot { start, end: start + len, dev, path: paths[n].clone() };
        // One after a gap, the other right behind it and of a size that is not a multiple of 4096.
        let r = Reader { disk, snapshots: vec![snapshot(98304, 32768 - 512, b, 2), snapshot(32768, 65536, a, 1)] };
        let expected: Vec<u8> = (0..MIB).map(|o| if (32768..98304).contains(&o) { 2 } else if (98304..131072 - 512).contains(&o) { 3 } else { 1 }).collect();
        for (o, n) in [(0, MIB), (0, 4096), (32768, 4096), (28672, 8192), (90112, 65536), (98304 - 512, 1024), (131072 - 1024, 1024), (MIB - 512, 512)] {
            let mut buf = vec![0u8; n as usize];
            r.read_exact_at(&mut buf, o).unwrap();
            assert!(buf == expected[o as usize..(o + n) as usize], "offset {o} length {n}");
        }
        // Past the end of the snapshot: an error that names it, never other data.
        let short = Reader { disk: open(&paths[0]).unwrap(), snapshots: vec![snapshot(0, 131072, open(&paths[1]).unwrap(), 1)] };
        assert!(short.read_exact_at(&mut [0u8; 8192], 65536).unwrap_err().to_string().contains("snapshot"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_a_luks_header_may_be_missing_from_a_snapshot() {
        let sized = |fs| Partition { length: 1 << 30, ..part("zzsda2", 2, fs, true) };
        let (luks, lvm) = (sized(Fs::Luks), sized(Fs::Lvm));
        assert_eq!((head(&luks, 1 << 30), head(&lvm, 1 << 30)), (Ok(0), Ok(0)));
        assert_eq!(head(&luks, (1 << 30) - 16 * MIB), Ok(16 * MIB));
        assert!(head(&lvm, (1 << 30) - 16 * MIB).is_err());
        // Longer than the partition, off the grid, or too much missing.
        assert!(head(&luks, (1 << 30) + 4096).is_err());
        assert!(head(&luks, (1 << 30) - 512).is_err());
        assert!(head(&luks, (1 << 30) - 300 * MIB).is_err());
        assert!(head(&luks, 0).is_err());
    }

    /// Reads from a vector as a device.
    fn read(data: &[u8]) -> impl Fn(&mut [u8], u64) -> std::io::Result<()> {
        move |b, o| {
            b.copy_from_slice(&data[o as usize..o as usize + b.len()]);
            Ok(())
        }
    }

    #[test]
    fn a_device_that_shows_other_data_is_refused() {
        // Noise in the first half, never written after it.
        let len = 4 * MIB as usize;
        let noise = |seed: u64| (0..len as u64).map(move |i| (xxhash_rust::xxh3::xxh3_64_with_seed(&(i / 8).to_le_bytes(), seed) >> (i % 8 * 8)) as u8);
        let partition: Vec<u8> = noise(1).enumerate().map(|(i, b)| if i < len / 2 { b } else { 0 }).collect();
        let verdict = |partition: &[u8], snapshot: &[u8]| {
            let (same, different) = compare(partition.len() as u64, read(partition), read(snapshot)).unwrap();
            same_data(same, different)
        };
        assert!(verdict(&partition, &partition).is_ok());
        // Half of it written since: still the same partition.
        let mut later = partition.clone();
        later.iter_mut().zip(noise(2)).enumerate().filter(|(i, _)| (i / BLOCK).is_multiple_of(2)).for_each(|(_, (b, n))| *b = n);
        assert!(verdict(&later, &partition).is_ok());
        // The opened volume: other bytes everywhere, where the partition is blank too.
        assert!(verdict(&partition, &noise(3).collect::<Vec<_>>()).is_err());
        // The same data 1 MiB off.
        let mut shifted = partition.clone();
        shifted.rotate_left(MIB as usize);
        assert!(verdict(&partition, &shifted).is_err());
        // Nothing to go by.
        assert!(verdict(&vec![0; len], &vec![0; len]).unwrap_err().contains("blank"));
        assert!(verdict(&vec![0; len], &noise(3).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn root_is_followed_down_to_its_partitions() {
        // A volume (dm-2) on two opened LUKS partitions.
        let sys = dir("sys");
        for d in ["dm-2/slaves/dm-0", "dm-2/slaves/dm-1", "dm-0/slaves/zzsda2", "dm-1/slaves/zzsdb1", "zzsda2/partition", "zzsdb1/partition", "zzsdc/slaves"] {
            std::fs::create_dir_all(sys.join(d)).unwrap();
        }
        let below = |n: &str| {
            let mut out = Vec::new();
            partitions_below(&sys, n, &mut out, 0);
            out.sort();
            out
        };
        assert_eq!(below("dm-2"), ["zzsda2", "zzsdb1"]);
        assert_eq!((below("dm-0"), below("zzsda2")), (vec!["zzsda2".to_string()], vec!["zzsda2".to_string()]));
        assert!(below("zzsdc").is_empty() && below("overlay").is_empty());
        // A btrfs on both opened partitions shows only one of them as the source of its mount.
        for d in ["u1/devices/dm-0", "u1/devices/dm-1", "u2/devices/zzsdc", "features"] {
            std::fs::create_dir_all(sys.join("btrfs").join(d)).unwrap();
        }
        let mut siblings = with_btrfs_siblings(&sys.join("btrfs"), "dm-1");
        siblings.sort();
        assert_eq!(siblings, ["dm-0", "dm-1"]);
        assert_eq!(with_btrfs_siblings(&sys.join("btrfs"), "dm-7"), ["dm-7"]);
        std::fs::remove_dir_all(&sys).unwrap();
    }

    #[test]
    fn system_mounts_are_noted_on_the_partitions_below() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mounted = Partition { mount_path: "/boot/efi".into(), mounts: vec!["/boot/efi".into()], ..part("zzsda1", 1, Fs::Vfat, false) };
        let luks = |name: &str, n| (part(name, n, Fs::Luks, true), Source::Raw);
        let all = || vec![disk("zzsda", vec![(mounted.clone(), Source::Raw), luks("zzsda2", 2), luks("zzsda3", 3)]), disk("zzsdb", vec![luks("zzsdb1", 1)])];
        let noted = |disks: &[(Disk, Vec<Interval>)]| {
            let of = |p: &Partition| (p.name.clone(), p.mounts.join(" "), holds_system(p));
            let layout: Vec<_> = disks.iter().flat_map(|(d, _)| &d.partitions).map(of).collect();
            assert_eq!(layout, disks.iter().flat_map(|(_, iv)| iv).filter_map(|i| i.part.as_ref()).map(of).collect::<Vec<_>>());
            assert!(disks.iter().flat_map(|(d, _)| &d.partitions).skip(1).all(|p| p.mount_path.is_empty()));
            layout.into_iter().filter(|(_, m, _)| !m.is_empty()).map(|(n, m, s)| format!("{n}:{m}:{s}")).collect::<Vec<_>>()
        };
        // The ESP is mounted itself: as before, it does not count as the system's partition.
        let mut d = all();
        mark(&mut d, "/", &names(&["zzsda2", "zzsdb1"]));
        mark(&mut d, "/boot", &names(&["zzsda3"]));
        mark(&mut d, "/", &names(&["zzsda2"]));
        mark(&mut d, "/boot/efi", &names(&["zzsda1"]));
        assert_eq!(noted(&d), ["zzsda1:/boot/efi:false", "zzsda2:/:true", "zzsda3:/boot:true", "zzsdb1:/:true"]);
        // Half of it on a disk that is not backed up; nothing found.
        let mut d = all();
        mark(&mut d, "/", &names(&["zzsda2", "zzsdc1"]));
        mark(&mut d, "/", &[]);
        assert_eq!(noted(&d), ["zzsda1:/boot/efi:false"]);
    }

    #[test]
    fn an_entry_that_moved_is_not_a_copy_in_use() {
        let c = cfg(&["zzsda1"], &[("zzsda2", "/dev/zz")]);
        assert!(from(&c, "zzsda1").unwrap().is_empty());
        assert_eq!(from(&c, "zzsda2").unwrap(), ["/dev/zz"]);
        assert!(from(&c, "zzsda3").is_err());
    }

    #[test]
    fn the_server_is_not_given_what_it_may_not_mount() {
        let mounted = |name: &str, n, fs, path: &str| Partition { mount_path: path.into(), mounts: vec![path.into()], read_only: false, ..part(name, n, fs, false) };
        let (esp, xfs, root) = (mounted("zzsda1", 1, Fs::Vfat, "/boot"), mounted("zzsda2", 2, Fs::Xfs, "/data"), mounted("zzsda3", 3, Fs::Ext(4), "/"));
        let disks = [disk("zzsda", vec![(esp, Source::Raw), (xfs, Source::Raw), (root, Source::Vol(0)), (part("zzsda4", 4, Fs::Luks, true), Source::Raw)])];
        let mut map: serde_json::Map<String, serde_json::Value> = ["/", "/boot", "/data"].iter().map(|m| (m.to_string(), true.into())).collect();
        withhold(&mut map, &disks);
        assert_eq!(map.keys().collect::<Vec<_>>(), ["/", "/boot"]);
    }
}
