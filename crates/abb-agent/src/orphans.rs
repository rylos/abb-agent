//! Status and startup report usage. Each backup enforces the limit on its selected volumes.
use crate::disk::{Fs, Partition};
use btrfs_image::{Filesystem, capture::{OrphanUsage, orphan_usage}};

const MIB: u64 = 1 << 20;

fn report(name: &str, usage: &OrphanUsage, limit: u32) -> (bool, String) {
    let over = usage.bytes > u64::from(limit) * MIB;
    let files = if usage.files == 1 { "file" } else { "files" };
    let mut line = format!(
        "{name} · {} deleted open {files} · ~{:.3} / {limit} MiB",
        usage.files, usage.bytes as f64 / MIB as f64
    );
    if over {
        line.push_str(" · orphan_capture_limit_mib exceeded");
    }
    (over, line)
}

fn largest(usage: &OrphanUsage) -> String {
    usage.largest.map_or_else(String::new, |(subvol, ino, bytes)| {
        format!(", largest contributor: subvolume {subvol} inode {ino} ({:.2} MiB)", bytes as f64 / MIB as f64)
    })
}

fn measure(p: &Partition) -> Result<OrphanUsage, btrfs_image::Error> {
    let read = || Filesystem::open(&p.device()).and_then(|fs| orphan_usage(&fs));
    match read() {
        // A commit can replace a tree node during the read. Retry from a fresh superblock.
        Err(btrfs_image::Error::Changed { .. }) => read(),
        other => other,
    }
}

pub fn check(parts: &[Partition], selection: &crate::backup::Selection, mut show: impl FnMut(bool, &str, &str)) {
    let limit = crate::config::get().btrfs.orphan_capture_limit_mib;
    for p in parts.iter().filter(|p| p.fs == Fs::Btrfs && selection.selects(p)) {
        let name = crate::backup::alias(p);
        match measure(p) {
            Ok(usage) => {
                let (warn, line) = report(&name, &usage, limit);
                show(warn, &line, &largest(&usage));
            }
            Err(e) => show(true, &format!("{name}: cannot estimate deleted open files: {e}"), ""),
        }
    }
}

/// The backup plan already omits unselected partitions. Check all of it before
/// running any pre-script, creating the first snapshot or freezing ext volumes.
pub fn precheck(parts: &[Partition]) -> Result<(), String> {
    precheck_with(parts, crate::config::get().btrfs.orphan_capture_limit_mib, measure)
}

pub(crate) fn precheck_with(
    parts: &[Partition], limit: u32,
    mut read: impl FnMut(&Partition) -> Result<OrphanUsage, btrfs_image::Error>,
) -> Result<(), String> {
    for p in parts.iter().filter(|p| p.fs == Fs::Btrfs) {
        let name = crate::backup::alias(p);
        let usage = read(p).map_err(|e| format!("Btrfs precheck failed on {name}: cannot measure deleted open files: {e}"))?;
        let (over, line) = report(&name, &usage, limit);
        if over {
            return Err(format!("Btrfs precheck failed on {line}{}", largest(&usage)));
        }
        eprintln!("Btrfs precheck: {line}");
    }
    Ok(())
}

#[test]
fn warn_only_above_budget() {
    let mut usage = OrphanUsage::default();
    assert_eq!(report("/", &usage, 0), (false, "/ · 0 deleted open files · ~0.000 / 0 MiB".into()));
    usage.files = 1;
    usage.bytes = MIB;
    assert_eq!(report("/", &usage, 1), (false, "/ · 1 deleted open file · ~1.000 / 1 MiB".into()));
    assert!(report("/", &usage, 0).0);
    usage.bytes += 4096;
    usage.largest = Some((257, 42, MIB));
    let (warn, line) = report("/", &usage, 1);
    assert!(warn);
    assert_eq!(line, "/ · 1 deleted open file · ~1.004 / 1 MiB · orphan_capture_limit_mib exceeded");
    assert!(largest(&usage).contains("inode 42"));
    assert!(!report("/", &usage, 4096).0);
}
