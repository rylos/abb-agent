//! Partitions copied byte for byte because the user lists them (`[raw]` in the configuration):
//! LUKS, LVM and anything else the agent does not read, which it otherwise leaves out.
//!
//! They go through the same path as the EFI system partition: raw areas of the disk image, of
//! which an incremental sends the pieces whose digest changed. Nothing here knows what is inside.
//! Read while the system may be writing to them, the copy is not a point in time and cannot be
//! verified: that is the user's choice, and each run says it, in the journal and in the console.

use crate::backup::{Interval, Skip, Source, alias, unreadable};
use crate::config::{self, Raw};
use crate::disk::{self, Disk, Fs, Partition};
use std::path::Path;

const SYS_BLOCK: &str = "/sys/class/block";

/// Kernel name of the partition an entry of `[raw]` names: a path (/dev/disk/by-partuuid/…)
/// resolved to its device, or the kernel name itself.
fn kernel_name(entry: &str) -> Option<String> {
    if entry.starts_with('/') {
        Some(std::fs::canonicalize(entry).ok()?.file_name()?.to_string_lossy().into_owned())
    } else {
        Some(entry.to_string())
    }
}

fn listed(cfg: &Raw, name: &str) -> bool {
    cfg.in_use.iter().any(|e| kernel_name(e).as_deref() == Some(name))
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
    cfg.in_use.iter().map(String::as_str).filter(|e| !known(e)).collect()
}

/// The partitions copied raw because `[raw]` lists them. The NAS is not given them to mount:
/// it fails a version with a volume it cannot mount, and it may not be able to mount what the
/// agent does not read, or copied while in use.
pub fn partitions(disks: &[(Disk, Vec<Interval>)]) -> impl Iterator<Item = &Partition> {
    disks.iter().flat_map(|(_, iv)| iv).filter(|i| requested(i)).filter_map(|i| i.part.as_ref())
}

/// Says how each partition of `[raw]` is copied. One copied while in use does not make the
/// backup partial, although the copy is not a point in time and may hold damaged files: Synology's
/// recovery media does not offer a partial version for *Entire device*, the one way it restores
/// such a machine whole.
pub fn report(disks: &[(Disk, Vec<Interval>)]) {
    for p in partitions(disks) {
        let fs = if p.fs.name().is_empty() { "unknown filesystem" } else { p.fs.name() };
        if p.in_use() {
            eprintln!("/dev/{}: {fs}, copied raw while in use: not a point in time, files written meanwhile may be damaged", p.name);
            crate::ui::step(crate::ui::Mark::Warn, &format!("/dev/{}  {fs} · copied raw while in use: not a point in time", p.name));
        } else {
            eprintln!("/dev/{}: {fs}, copied raw", p.name);
            crate::ui::step(crate::ui::Mark::Ok, &format!("/dev/{}  {fs} · copied raw", p.name));
        }
    }
}

/// The name a volume goes by in the task's log in the ABB console. The console shows only its own
/// texts, with this name in them: that of a partition copied while in use carries the warning.
/// `p` is the partition of `i`.
pub fn log_name(i: &Interval, p: &Partition) -> String {
    if requested(i) && p.in_use() { format!("{} (raw copy while in use, may be inconsistent)", alias(p)) } else { alias(p) }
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

    fn cfg(in_use: &[&str]) -> Raw {
        Raw { in_use: in_use.iter().map(|s| s.to_string()).collect() }
    }

    /// A directory of its own for test `name`.
    fn dir(name: &str) -> std::path::PathBuf {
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
        let (missed, iv) = run(&cfg(&["zzsda1", "zzsda2", "zzsda3", "zzsda4", "zzsda5", "zzsda7"]));
        let raw: Vec<bool> = iv.iter().map(requested).collect();
        assert_eq!(raw, [false, true, false, false, false, false, true]);
        // Only a partition that the source type leaves out is missed.
        assert!(missed && !run(&cfg(&["zzsda2", "zzsda3", "zzsda4"])).0);
        assert_eq!(iv.iter().map(|i| i.kind).collect::<Vec<_>>(), [2, 2, 2, 5, 5, 5, 2]);
        assert_eq!((iv[2].source, iv[4].source, iv[5].source), (Source::Vol(0), Source::Excluded(Skip::NotSelected), unsupported));
    }

    #[test]
    fn entries_are_resolved_and_the_unknown_ones_reported() {
        let d = dir("names");
        std::fs::write(d.join("zzsda2"), "").unwrap();
        std::os::unix::fs::symlink("zzsda2", d.join("by-partuuid")).unwrap();
        let link = d.join("by-partuuid").to_string_lossy().into_owned();
        let c = cfg(&[&link, "/nonexistent/zzsda1", "zzsda9", "zzsda1"]);
        assert!(listed(&c, "zzsda2") && listed(&c, "zzsda1") && !listed(&c, "zzsda3"));
        let (known, _) = disk("zzsda", vec![(part("zzsda1", 1, Fs::Luks, true), Source::Raw), (part("zzsda2", 2, Fs::Luks, true), Source::Raw)]);
        assert_eq!(missing_with(&c, &[known]), ["/nonexistent/zzsda1", "zzsda9"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_copy_in_use_is_named_with_the_warning_in_the_console() {
        use crate::backup::{LOG_VOLUME_DONE, LOG_VOLUME_START};
        use crate::stream::{Piece, plan_full, plan_incremental};
        // The names in the log entries of a disk with `p`, the same in a full backup and in an
        // incremental.
        let names = |p: Partition, source| {
            let (d, iv) = disk("zzsda", vec![(p, source)]);
            let logs = |plan: Vec<Piece>| plan.into_iter().filter_map(|x| if let Piece::Log(t, a) = x { Some((t, a)) } else { None }).collect::<Vec<_>>();
            let full = logs(plan_full(&d, &iv, &[]));
            assert_eq!(full, logs(plan_incremental(&iv, &[], &[])));
            full
        };
        let both = |a: &str| vec![(LOG_VOLUME_START, a.to_string()), (LOG_VOLUME_DONE, a.to_string())];
        assert_eq!(names(part("zzsda2", 2, Fs::Luks, true), Source::Raw), both("/dev/zzsda2 (raw copy while in use, may be inconsistent)"));
        assert_eq!(names(part("zzsda2", 2, Fs::Luks, false), Source::Raw), both("/dev/zzsda2"));
        // Mounted here: in use if read-write.
        let xfs = |read_only| Partition { mount_path: "/data".into(), mounts: vec!["/data".into()], read_only, ..part("zzsda3", 3, Fs::Xfs, false) };
        assert_eq!(names(xfs(false), Source::Raw), both("/data (raw copy while in use, may be inconsistent)"));
        assert_eq!(names(xfs(true), Source::Raw), both("/data"));
        // An ESP in use, copied without [raw]: not for this to say. Left out: no entries.
        let esp = Partition { mount_path: "/boot/efi".into(), read_only: false, ..part("zzsda1", 1, Fs::Vfat, false) };
        assert_eq!(names(esp, Source::Raw), both("/boot/efi"));
        assert!(names(part("zzsda2", 2, Fs::Luks, true), Source::Excluded(Skip::Unsupported)).is_empty());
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
    fn the_server_is_not_given_what_it_may_not_mount() {
        let mounted = |name: &str, n, fs, path: &str| Partition { mount_path: path.into(), mounts: vec![path.into()], read_only: false, ..part(name, n, fs, false) };
        let (esp, xfs, root) = (mounted("zzsda1", 1, Fs::Vfat, "/boot"), mounted("zzsda2", 2, Fs::Xfs, "/data"), mounted("zzsda3", 3, Fs::Ext(4), "/"));
        let disks = [disk("zzsda", vec![(esp, Source::Raw), (xfs, Source::Raw), (root, Source::Vol(0)), (part("zzsda4", 4, Fs::Luks, true), Source::Raw)])];
        assert_eq!(partitions(&disks).map(|p| p.name.as_str()).collect::<Vec<_>>(), ["zzsda2", "zzsda4"]);
    }
}
