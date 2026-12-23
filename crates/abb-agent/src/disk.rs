//! Discovery of disks, GPT partitions, filesystems and mounts, without external programs
//! (sysfs, GPT table read from the disk, filesystem superblocks, mountinfo).

use btrfs_image::device::Device;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const GUID_ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const GUID_BIOS_BOOT: &str = "21686148-6449-6E6F-744E-656564454649";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fs {
    None,
    Btrfs,
    Vfat,
    /// ext2, ext3 or ext4 (2, 3, 4).
    Ext(u8),
    Xfs,
    Swap,
    /// LVM physical volume.
    Lvm,
    /// LUKS encrypted container.
    Luks,
}

impl Fs {
    /// Name as reported by blkid (`file_system` field of the device spec).
    pub fn name(&self) -> &str {
        match self {
            Fs::None => "",
            Fs::Btrfs => "btrfs",
            Fs::Vfat => "vfat",
            Fs::Ext(2) => "ext2",
            Fs::Ext(3) => "ext3",
            Fs::Ext(_) => "ext4",
            Fs::Xfs => "xfs",
            Fs::Swap => "swap",
            Fs::Lvm => "LVM2_member",
            Fs::Luks => "crypto_LUKS",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Partition {
    /// e.g. "nvme0n1p2"
    pub name: String,
    pub number: u32,
    /// Bytes from the start of the disk.
    pub offset: u64,
    pub length: u64,
    pub type_guid: String,
    pub fs: Fs,
    /// Filesystem UUID (btrfs/ext) or FAT serial "XXXX-XXXX".
    pub fs_uuid: String,
    /// Main mount point ("/" if present), empty if not mounted.
    pub mount_path: String,
    /// All mount points (a btrfs volume is often mounted several times, one per subvolume).
    pub mounts: Vec<String>,
    /// Mounted read-only (meaningful only if mounted).
    pub read_only: bool,
    /// Not mounted here but held by the kernel: mounted in another mount namespace, a member of
    /// a ZFS pool or md array, mapped by device-mapper. Someone may be writing to it.
    pub busy: bool,
}

impl Partition {
    pub fn device(&self) -> PathBuf {
        PathBuf::from("/dev").join(&self.name)
    }

    pub fn is_esp(&self) -> bool {
        self.type_guid == GUID_ESP
    }

    pub fn is_bios_boot(&self) -> bool {
        self.type_guid == GUID_BIOS_BOOT
    }

    /// Someone may be writing to it while it is read: mounted read-write, or held by the kernel.
    pub fn in_use(&self) -> bool {
        if self.mount_path.is_empty() { self.busy } else { !self.read_only }
    }

    /// `attribute` mask of the device spec (1 normal, |8 ESP, |0x40 BIOS boot).
    pub fn attribute(&self) -> u32 {
        if self.is_esp() {
            9
        } else if self.is_bios_boot() {
            65
        } else {
            1
        }
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    /// e.g. "nvme0n1"
    pub name: String,
    /// Name of its image on the server without ".img": the kernel name the disk had when it
    /// was first backed up, kept when the kernel names it differently (see `state::image_names`).
    pub image: String,
    pub size: u64,
    pub sector_size: u32,
    /// "GPT" (MBR not supported yet).
    pub layout: String,
    /// Sorted by offset.
    pub partitions: Vec<Partition>,
}

impl Disk {
    pub fn device(&self) -> PathBuf {
        PathBuf::from("/dev").join(&self.name)
    }

    /// Image name on the server ("nvme0n1.img").
    pub fn image_name(&self) -> String {
        format!("{}.img", self.image)
    }
}

fn read_trim(p: impl AsRef<Path>) -> std::io::Result<String> {
    Ok(fs::read_to_string(p)?.trim().to_string())
}

fn read_u64(p: impl AsRef<Path>) -> std::io::Result<u64> {
    read_trim(&p)?
        .parse()
        .map_err(|_| std::io::Error::other(format!("{}: invalid number", p.as_ref().display())))
}

/// A disk as `status` and the backup view show it: `nvme0n1 (931.5 GiB)`, plus `· system` when
/// it holds `/`.
pub fn label(d: &Disk) -> String {
    let system = system_disk().is_ok_and(|s| s == d.name);
    format!("{} ({}){}", d.name, crate::ui::size(d.size), if system { " · system" } else { "" })
}

/// Disk containing partition `part` (e.g. "nvme0n1p2" → "nvme0n1"). A device-mapper or md
/// device (LUKS, LVM, RAID: "dm-0") is followed down to the disk it sits on.
pub fn parent_disk(part: &str) -> std::io::Result<String> {
    let mut disks = Vec::new();
    physical_disks(part, &mut disks, 0)?;
    match disks.as_slice() {
        [d] => Ok(d.clone()),
        _ => Err(std::io::Error::other(format!(
            "{part} spans the disks {}: name the ones to back up in `disks`",
            disks.join(", ")
        ))),
    }
}

/// Disks under block device `name`, through the devices it is built on (`slaves`).
fn physical_disks(name: &str, out: &mut Vec<String>, depth: u8) -> std::io::Result<()> {
    let sys = Path::new("/sys/class/block").join(name);
    let mut below: Vec<String> = fs::read_dir(sys.join("slaves"))
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect())
        .unwrap_or_default();
    below.sort();
    if !below.is_empty() && depth < 8 {
        for b in below {
            physical_disks(&b, out, depth + 1)?;
        }
        return Ok(());
    }
    let link = fs::canonicalize(&sys)?;
    let parent = link.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
    let disk = match parent {
        Some(p) if Path::new("/sys/block").join(&p).exists() => p,
        _ => name.to_string(),
    };
    if !out.contains(&disk) {
        out.push(disk);
    }
    Ok(())
}

/// Whether `name` (under /sys/block) is a physical disk worth backing up: not a virtual
/// device (loop, zram, ram, device-mapper, md, optical) and not removable or on USB.
fn is_internal_disk(name: &str) -> bool {
    const VIRTUAL: &[&str] = &["loop", "zram", "ram", "dm-", "md", "sr", "nbd", "fd"];
    if VIRTUAL.iter().any(|v| name.starts_with(v)) {
        return false;
    }
    let sys = Path::new("/sys/block").join(name);
    if read_trim(sys.join("removable")).is_ok_and(|r| r == "1") || read_u64(sys.join("size")).unwrap_or(0) == 0 {
        return false;
    }
    !fs::canonicalize(&sys).is_ok_and(|p| p.to_string_lossy().contains("/usb"))
}

/// The kernel sees partitions on disk `name` (whatever the table type).
pub fn has_partitions(name: &str) -> bool {
    fs::read_dir(Path::new("/sys/block").join(name))
        .is_ok_and(|d| d.filter_map(|e| e.ok()).any(|e| e.path().join("partition").exists()))
}

/// An identifier of the disk that does not depend on the order the kernel finds disks in: the
/// WWID (NVMe EUI/NGUID, SCSI/SATA WWN) or else model and serial number.
pub fn stable_id(name: &str) -> Option<String> {
    let sys = Path::new("/sys/block").join(name);
    for p in [sys.join("wwid"), sys.join("device/wwid")] {
        if let Ok(w) = read_trim(p)
            && !w.is_empty()
        {
            return Some(w.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }
    let model = read_trim(sys.join("device/model")).unwrap_or_default();
    // virtio-blk has `serial` on the disk, SCSI/SATA under the device.
    for p in [sys.join("serial"), sys.join("device/serial")] {
        if let Ok(serial) = read_trim(p)
            && !serial.is_empty()
        {
            return Some(format!("{model} {serial}").trim().to_string());
        }
    }
    // SCSI device identification page (what udev's /dev/disk/by-id/scsi-… names come from).
    let vpd = fs::read(sys.join("device/vpd_pg83")).ok().filter(|v| v.len() > 4)?;
    Some(format!("vpd83:{}", vpd.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// Kernel name of a disk named in the configuration: a kernel name ("nvme0n1"), a device path
/// (stable ones such as /dev/disk/by-id/…, also of a partition: its disk is taken), or "system"
/// for the disk holding `/`.
pub fn resolve(entry: &str) -> std::io::Result<String> {
    if entry == "system" {
        return system_disk();
    }
    let name = if entry.starts_with('/') {
        let dev = fs::canonicalize(entry).map_err(|e| std::io::Error::new(e.kind(), format!("{entry}: {e}")))?;
        parent_disk(&dev.file_name().unwrap_or_default().to_string_lossy())?
    } else {
        entry.to_string()
    };
    if !Path::new("/sys/block").join(&name).exists() {
        return Err(std::io::Error::other(format!("{entry}: no such disk")));
    }
    Ok(name)
}

/// Internal disks of the machine, sorted by name.
pub fn internal_disks() -> std::io::Result<Vec<String>> {
    let mut out: Vec<String> = fs::read_dir("/sys/block")?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| is_internal_disk(n))
        .collect();
    out.sort();
    Ok(out)
}

/// Disk containing the filesystem mounted at `/`.
pub fn system_disk() -> std::io::Result<String> {
    let mounts = mounts()?;
    let root = mounts
        .iter()
        .find(|m| m.target == "/")
        .ok_or_else(|| std::io::Error::other("mount of / not found"))?;
    // By device number: the source may be a name such as /dev/root. Btrfs has an anonymous
    // device number instead, and a real source.
    let dev = match fs::canonicalize(Path::new("/sys/dev/block").join(&root.dev)) {
        Ok(sys) => sys,
        Err(_) => fs::canonicalize(&root.source)?,
    };
    parent_disk(&dev.file_name().unwrap().to_string_lossy())
}

#[derive(Debug)]
pub struct Mount {
    /// What of the filesystem is mounted: "/" for all of it.
    pub root: String,
    pub source: String,
    pub target: String,
    /// Superblock options ("rw,…" or "ro,…").
    pub super_options: String,
    /// Device number "major:minor" (anonymous for btrfs).
    pub dev: String,
}

/// What is mounted on the machine: in a container, on the host if the agent sees it.
pub fn mounts() -> std::io::Result<Vec<Mount>> {
    Ok(parse_mountinfo(&crate::container::mountinfo()?))
}

/// What is mounted where the agent itself runs.
pub fn own_mounts() -> std::io::Result<Vec<Mount>> {
    Ok(parse_mountinfo(&fs::read_to_string("/proc/self/mountinfo")?))
}

pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(" - ")?;
            let dev = a.split(' ').nth(2)?.to_string();
            let root = unescape(a.split(' ').nth(3)?);
            let target = unescape(a.split(' ').nth(4)?);
            let source = unescape(b.split(' ').nth(1)?);
            let super_options = b.split(' ').nth(2).unwrap_or("").to_string();
            Some(Mount { root, source, target, super_options, dev })
        })
        .collect()
}

/// Mounts of the block device `devpath` whose number is `dev` ("major:minor", from sysfs). The
/// number is what identifies it: the source may be /dev/root, a symlink or a stale name. Btrfs
/// mounts carry an anonymous number, and are recognised by their source.
fn mounts_of<'a>(mounts: &'a [Mount], dev: &str, devpath: &Path) -> Vec<&'a Mount> {
    mounts
        .iter()
        .filter(|m| {
            (!dev.is_empty() && m.dev == dev)
                || Path::new(&m.source) == devpath
                || fs::canonicalize(&m.source).is_ok_and(|p| p == devpath)
        })
        .collect()
}

/// Where that block device is mounted, the path that names it first, and whether it is read-only.
pub fn mounted_at(mounts: &[Mount], dev: &str, devpath: &Path) -> (Vec<String>, bool) {
    let mine = mounts_of(mounts, dev, devpath);
    let read_only = mine.iter().all(|m| m.super_options.split(',').any(|o| o == "ro"));
    let mut targets: Vec<String> = mine.iter().map(|m| m.target.clone()).collect();
    targets.sort_by_key(|t| (t != "/", t.len()));
    (targets, read_only)
}

/// The block device with number `dev` exists and may be mounted somewhere: it can only be ruled out
/// by opening it exclusively.
pub fn maybe_mounted(dev: u64) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let sys = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
    let Ok(sys) = fs::canonicalize(sys) else { return false };
    let node = Path::new("/dev").join(sys.file_name().unwrap_or_default());
    fs::OpenOptions::new().read(true).custom_flags(libc::O_EXCL).open(node).is_err()
}

/// The UUID of the filesystem on the block device `source` of a mount: unlike the device's name, it
/// is the same after a reboot.
pub fn uuid_of(source: &str) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let path = fs::canonicalize(source).ok()?;
    if !fs::metadata(&path).ok()?.file_type().is_block_device() {
        return None;
    }
    let (_, uuid) = probe_fs(&Device::open(&path).ok()?, 0, u64::MAX).ok()?;
    (!uuid.is_empty()).then_some(uuid)
}

/// The paths where the filesystem with device number `dev` is mounted.
pub fn mounts_of_number(mounts: &[Mount], dev: u64) -> Vec<String> {
    let dev = format!("{}:{}", libc::major(dev), libc::minor(dev));
    mounts.iter().filter(|m| m.dev == dev).map(|m| m.target.clone()).collect()
}

/// The kernel holds the block device exclusively (a mount, ZFS, md, device-mapper, swap): an
/// exclusive open fails with EBUSY.
fn claimed(devpath: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    match fs::OpenOptions::new().read(true).custom_flags(libc::O_EXCL).open(devpath) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(libc::EBUSY),
    }
}

/// mountinfo encodes spaces and the like as \040.
fn unescape(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len()
            && let Ok(n) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(n as char);
                i += 4;
                continue;
            }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

pub fn scan(name: &str) -> std::io::Result<Disk> {
    let sys = Path::new("/sys/block").join(name);
    let sector_size = read_u64(sys.join("queue/logical_block_size"))? as u32;
    let size = read_u64(sys.join("size"))? * 512;
    let dev = Device::open(&Path::new("/dev").join(name))?;
    let gpt = read_gpt(&dev, sector_size as u64)?;
    let mounts = mounts()?;

    let mut partitions = Vec::new();
    for entry in fs::read_dir(&sys)? {
        let entry = entry?;
        let pname = entry.file_name().to_string_lossy().into_owned();
        let psys = entry.path();
        if !psys.join("partition").exists() {
            continue;
        }
        let number = read_u64(psys.join("partition"))? as u32;
        let offset = read_u64(psys.join("start"))? * 512;
        let length = read_u64(psys.join("size"))? * 512;
        let type_guid = gpt.iter().find(|(n, _)| *n == number).map(|(_, g)| g.clone()).unwrap_or_default();
        let (fs, fs_uuid) = probe_fs(&dev, offset, length)?;
        let pdev = PathBuf::from(format!("/dev/{pname}"));
        let (targets, read_only) = mounted_at(&mounts, &read_trim(psys.join("dev")).unwrap_or_default(), &pdev);
        let mut mount_path = targets.first().cloned().unwrap_or_default();
        if crate::container::sees_host() && matches!(fs, Fs::Ext(_)) {
            // Where the filesystem can be opened and frozen, not under another mount.
            let rdev = fs::metadata(&pdev)?.rdev();
            let there = |t: &&String| crate::container::on_host(|| fs::metadata(t)).is_ok_and(|m| m.dev() == rdev);
            mount_path = targets.iter().find(there).cloned().unwrap_or_default();
        }
        let busy = mount_path.is_empty() && claimed(&pdev);
        partitions.push(Partition {
            name: pname,
            number,
            offset,
            length,
            type_guid,
            fs,
            fs_uuid,
            mount_path,
            mounts: targets,
            read_only,
            busy,
        });
    }
    partitions.sort_by_key(|p| p.offset);
    Ok(Disk { name: name.to_string(), image: name.to_string(), size, sector_size, layout: "GPT".into(), partitions })
}

fn guid(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
        u32::from_le_bytes(b[0..4].try_into().unwrap()),
        u16::from_le_bytes(b[4..6].try_into().unwrap()),
        u16::from_le_bytes(b[6..8].try_into().unwrap()),
        b[8],
        b[9],
        b[10..16].iter().map(|x| format!("{x:02X}")).collect::<String>()
    )
}

/// (partition number, type GUID) from the primary GPT table.
fn read_gpt(dev: &Device, sector: u64) -> std::io::Result<Vec<(u32, String)>> {
    let mut hdr = vec![0u8; sector as usize];
    dev.read_exact_at(&mut hdr, sector)?;
    if &hdr[0..8] != b"EFI PART" {
        return Err(std::io::Error::other("the disk has no GPT table (MBR not supported yet)"));
    }
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
    let count = u32::from_le_bytes(hdr[80..84].try_into().unwrap()) as usize;
    let esize = u32::from_le_bytes(hdr[84..88].try_into().unwrap()) as usize;
    let mut table = vec![0u8; count * esize];
    dev.read_exact_at(&mut table, entries_lba * sector)?;
    Ok((0..count)
        .filter_map(|i| {
            let e = &table[i * esize..(i + 1) * esize];
            (e[..16] != [0u8; 16]).then(|| (i as u32 + 1, guid(&e[..16])))
        })
        .collect())
}

fn uuid_str(b: &[u8]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Filesystem type and UUID from known superblocks.
fn probe_fs(dev: &Device, offset: u64, length: u64) -> std::io::Result<(Fs, String)> {
    if length < 128 * 1024 {
        return Ok((Fs::None, String::new()));
    }
    let mut head = vec![0u8; 128 * 1024];
    dev.read_exact_at(&mut head, offset)?;
    if &head[0x10040..0x10048] == b"_BHRfS_M" {
        return Ok((Fs::Btrfs, uuid_str(&head[0x10020..0x10030])));
    }
    if u16::from_le_bytes(head[1080..1082].try_into().unwrap()) == 0xEF53 {
        let sb = &head[1024..2048];
        let feat = |o: usize| u32::from_le_bytes(sb[o..o + 4].try_into().unwrap());
        // ext4: extent, 64bit, flex_bg, huge_file, … ; ext3: journal.
        let version = if feat(0x60) & !0x16 != 0 || feat(0x64) & !0x7 != 0 {
            4
        } else if feat(0x5C) & 0x4 != 0 {
            3
        } else {
            2
        };
        return Ok((Fs::Ext(version), uuid_str(&sb[0x68..0x78])));
    }
    if &head[0..4] == b"XFSB" {
        return Ok((Fs::Xfs, uuid_str(&head[32..48])));
    }
    if head[510] == 0x55 && head[511] == 0xAA {
        let serial = |o: usize| {
            let s = u32::from_le_bytes(head[o..o + 4].try_into().unwrap());
            format!("{:04X}-{:04X}", s >> 16, s & 0xffff)
        };
        if &head[0x52..0x57] == b"FAT32" {
            return Ok((Fs::Vfat, serial(0x43)));
        }
        if &head[0x36..0x39] == b"FAT" {
            return Ok((Fs::Vfat, serial(0x27)));
        }
    }
    if &head[512..520] == b"LABELONE" && &head[536..544] == b"LVM2 001" {
        return Ok((Fs::Lvm, String::new()));
    }
    if &head[0..6] == b"LUKS\xba\xbe" {
        return Ok((Fs::Luks, String::new()));
    }
    if &head[4086..4096] == b"SWAPSPACE2" {
        return Ok((Fs::Swap, uuid_str(&head[1036..1052])));
    }
    Ok((Fs::None, String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/root rw
23 22 0:31 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p3 rw,subvolid=257,subvol=/@home
24 22 259:1 / /boot ro,relatime shared:3 - vfat /dev/disk/by-uuid/ABCD-1234 ro,fmask=0022
25 22 0:22 / /proc rw,nosuid shared:4 - proc proc rw
26 22 259:4 / /mnt/my\\040disk rw shared:5 - ext4 /dev/nvme0n1p4 rw
";

    #[test]
    fn mounts_matched_by_device_number() {
        let m = parse_mountinfo(MOUNTINFO);
        assert_eq!(m.len(), 5);
        assert_eq!((m[0].dev.as_str(), m[0].source.as_str(), m[0].target.as_str()), ("259:2", "/dev/root", "/"));
        assert_eq!(m[4].target, "/mnt/my disk");
        // ext4 mounted from /dev/root: found by its number.
        let root = mounts_of(&m, "259:2", Path::new("/dev/zznvme0n1p2"));
        assert_eq!(root.iter().map(|m| m.target.as_str()).collect::<Vec<_>>(), ["/"]);
        assert!(!root[0].super_options.split(',').any(|o| o == "ro"));
        // vfat mounted through a symlink, read-only.
        let boot = mounts_of(&m, "259:1", Path::new("/dev/zznvme0n1p1"));
        assert_eq!(boot.len(), 1);
        assert!(boot[0].super_options.split(',').any(|o| o == "ro"));
        // btrfs: anonymous number, found by its source.
        let home = mounts_of(&m, "259:3", Path::new("/dev/nvme0n1p3"));
        assert_eq!(home.iter().map(|m| m.target.as_str()).collect::<Vec<_>>(), ["/home"]);
        assert_eq!(mounts_of_number(&m, libc::makedev(259, 4)), ["/mnt/my disk"]);
        assert!(!maybe_mounted(libc::makedev(4095, 1)), "no such device");
        // Nothing else claims an unrelated device.
        assert!(mounts_of(&m, "8:1", Path::new("/dev/zzsda1")).is_empty());
    }

    #[test]
    fn in_use() {
        let mut p = Partition {
            name: "x".into(),
            number: 1,
            offset: 0,
            length: 0,
            type_guid: String::new(),
            fs: Fs::None,
            fs_uuid: String::new(),
            mount_path: String::new(),
            mounts: vec![],
            read_only: true,
            busy: false,
        };
        assert!(!p.in_use());
        p.busy = true;
        assert!(p.in_use());
        (p.busy, p.mount_path, p.read_only) = (true, "/boot".into(), true);
        assert!(!p.in_use());
        p.read_only = false;
        assert!(p.in_use());
    }

    /// Device-mapper devices present on this machine (none on most CI hosts) resolve to the disk
    /// below them, never to themselves.
    #[test]
    fn dm_devices_resolve_to_their_disk() {
        let Ok(dir) = fs::read_dir("/sys/block") else { return };
        for e in dir.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("dm-") {
                continue;
            }
            match parent_disk(&name) {
                Ok(d) => {
                    assert!(!d.starts_with("dm-"), "{name} -> {d}");
                    assert!(Path::new("/sys/block").join(&d).exists(), "{name} -> {d}");
                }
                Err(e) => assert!(e.to_string().contains("spans the disks"), "{name}: {e}"),
            }
        }
    }
}
