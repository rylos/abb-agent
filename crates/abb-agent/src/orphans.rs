//! Report committed orphan data and check the estimate before snapshotting.
use crate::config::OrphanPrecheck;
use crate::disk::{Fs, Partition};
use btrfs_image::{Error, Filesystem, capture::{OrphanUsage, orphan_usage}};
use std::time::Duration;

const MIB: u64 = 1 << 20;

fn report(name: &str, usage: &OrphanUsage, limit: u32) -> (bool, String) {
    let budget = u64::from(limit) * MIB;
    let over = usage.bytes > budget;
    let files = if usage.files == 1 { "file" } else { "files" };
    let mut line = format!(
        "{name} · {} deleted open {files} · ~{:.1} / {limit} MiB",
        usage.files, usage.bytes as f64 / MIB as f64
    );
    if budget != 0 {
        let pct = 100.0 * usage.bytes as f64 / budget as f64;
        if over && pct < 100.05 {
            line.push_str(" (>100%)");
        } else {
            line.push_str(&format!(" ({pct:.1}%)"));
        }
    }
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

fn measure(p: &Partition) -> Result<OrphanUsage, Error> {
    orphan_usage(&Filesystem::open(&p.device())?)
}

// A commit can replace a node under us. Reopen from a fresh superblock on each attempt.
// Only the backup waits. A status query should remain responsive.
fn retry(mut read: impl FnMut() -> Result<OrphanUsage, Error>, mut sleep: impl FnMut(Duration)) -> Result<OrphanUsage, Error> {
    for seconds in [1, 2, 4] {
        match read() {
            Err(Error::Changed { .. }) => {}
            Err(Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) => {}
            result => return result,
        }
        sleep(Duration::from_secs(seconds));
    }
    read()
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

/// The backup plan already omits unselected partitions. The actual capture
/// always enforces the limit, even if the estimate is advisory.
pub fn precheck(parts: &[Partition]) -> Result<(), String> {
    let cfg = &crate::config::get().btrfs;
    precheck_with(parts, cfg.orphan_capture_limit_mib, cfg.orphan_precheck, |p| {
        retry(|| measure(p), std::thread::sleep)
    })
}

pub(crate) fn precheck_with(
    parts: &[Partition], limit: u32, mode: OrphanPrecheck,
    mut read: impl FnMut(&Partition) -> Result<OrphanUsage, Error>,
) -> Result<(), String> {
    for p in parts.iter().filter(|p| p.fs == Fs::Btrfs) {
        let name = crate::backup::alias(p);
        let reason = match read(p) {
            Ok(usage) => {
                let (over, line) = report(&name, &usage, limit);
                if !over {
                    eprintln!("Btrfs precheck: {line}");
                    continue;
                }
                format!("{line}{}", largest(&usage))
            }
            Err(e) => format!("{name}: cannot measure deleted open files: {e}"),
        };
        match mode {
            OrphanPrecheck::Strict => return Err(format!("Btrfs precheck failed on {reason}")),
            OrphanPrecheck::Warn => {
                eprintln!("warning: Btrfs precheck: {reason}");
                crate::ui::step(crate::ui::Mark::Warn, &reason);
            }
        }
    }
    Ok(())
}

#[test]
fn warn_only_above_budget() {
    let mut usage = OrphanUsage::default();
    assert_eq!(report("/", &usage, 0), (false, "/ · 0 deleted open files · ~0.0 / 0 MiB".into()));
    usage.files = 1;
    usage.bytes = MIB;
    assert_eq!(report("/", &usage, 1), (false, "/ · 1 deleted open file · ~1.0 / 1 MiB (100.0%)".into()));
    assert!(report("/", &usage, 0).0);
    usage.bytes += 4096;
    usage.largest = Some((257, 42, MIB));
    let (warn, line) = report("/", &usage, 1);
    assert!(warn);
    assert_eq!(line, "/ · 1 deleted open file · ~1.0 / 1 MiB (100.4%) · orphan_capture_limit_mib exceeded");
    assert!(largest(&usage).contains("inode 42"));
    usage.bytes = 1024 * MIB + 4096;
    assert!(report("/", &usage, 1024).1.contains("(>100%)"));
    assert!(report("/", &usage, 4096).1.contains("(25.0%)"));
}

#[test]
fn retry_only_transient_errors() {
    let changed = || Error::Changed { logical: 0, reason: "reused".into() };
    let mut waits = Vec::new();
    let mut reads = [Err(changed()), Ok(OrphanUsage::default())].into_iter();
    assert!(retry(|| reads.next().unwrap(), |d| waits.push(d.as_secs())).is_ok());
    assert_eq!(waits, [1]);
    waits.clear();
    assert!(retry(|| Err(changed()), |d| waits.push(d.as_secs())).is_err());
    assert_eq!(waits, [1, 2, 4]);
    assert!(retry(|| Err(Error::Format("invalid".into())), |_| panic!("permanent error")).is_err());
}
