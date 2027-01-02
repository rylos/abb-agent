//! Advisory only: never prevent a backup or hide the task status on a read error.
use crate::disk::{Fs, Partition};
use btrfs_image::{Filesystem, capture::{OrphanUsage, orphan_usage}};

const MIB: u64 = 1 << 20;

fn report(name: &str, usage: &OrphanUsage, limit: u32) -> (bool, String) {
    let over = usage.bytes > u64::from(limit) * MIB;
    let mut line = format!(
        "{name}: estimated {:.2} MiB in {} deleted open files, orphan_capture_limit_mib={limit}",
        usage.bytes as f64 / MIB as f64, usage.files
    );
    if over {
        line.push_str(" exceeded; changes during backup may fail checksum verification");
        if let Some((subvol, ino, bytes)) = usage.largest {
            line.push_str(&format!(", largest contributor: subvolume {subvol} inode {ino} ({:.2} MiB)", bytes as f64 / MIB as f64));
        }
    }
    (over, line)
}

pub fn check(parts: &[Partition], selection: &crate::backup::Selection, mut show: impl FnMut(bool, &str)) {
    let limit = crate::config::get().btrfs.orphan_capture_limit_mib;
    for p in parts.iter().filter(|p| p.fs == Fs::Btrfs && selection.selects(p)) {
        let name = crate::backup::alias(p);
        match Filesystem::open(&p.device()).and_then(|fs| orphan_usage(&fs)) {
            Ok(usage) => {
                let (warn, line) = report(&name, &usage, limit);
                show(warn, &line);
            }
            Err(e) => show(true, &format!("{name}: cannot estimate deleted open files: {e}")),
        }
    }
}

#[test]
fn warn_only_above_budget() {
    let mut usage = OrphanUsage::default();
    assert!(!report("/", &usage, 0).0);
    usage.bytes = MIB;
    assert!(!report("/", &usage, 1).0);
    assert!(report("/", &usage, 0).0);
    usage.bytes += 4096;
    usage.largest = Some((257, 42, MIB));
    let (warn, line) = report("/", &usage, 1);
    assert!(warn && line.contains("orphan_capture_limit_mib=1 exceeded") && line.contains("inode 42"));
    assert!(!report("/", &usage, 4096).0);
}
