//! Prepares a btrfs volume for backup: snapshots all subvolumes, reads the generation,
//! captures the unprotected blocks and builds the map of used blocks.

use crate::capture::{self, Capture, Pinned};
use crate::disk::u64_at;
use crate::snapshot;
use crate::exclude;
use crate::usedmap::{Kind, UsedMap};
use std::sync::Arc;
use crate::{Error, Filesystem};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The agent's snapshot directory, in the volume root (subvolid=5).
pub const SNAP_DIR: &str = ".abb-snapshots";
const TOPLEVEL_ID: u64 = 5;

pub struct Prepared {
    pub fs: Filesystem,
    pub cap: Capture,
    pub map: UsedMap,
    /// Mounted volume root (subvolid=5).
    pub top: PathBuf,
    /// Snapshot directory for this run.
    pub run_dir: PathBuf,
    /// Subvolumes that could not be snapshotted (e.g. active swapfile): their data in the image
    /// is not consistent.
    pub unpinned: Vec<PathBuf>,
    /// Subvolumes left out of the image (paths from the top level).
    pub excluded: Vec<PathBuf>,
    pub snapshot_time: Duration,
    mounted_by_us: bool,
}

/// Volume root, already mounted or mounted by us at `/run/abb-agent/top-<uuid>`. In a container
/// (`ABB_AGENT_CONTAINER`, see abb-agent's container.rs) only ours: one that comes from the host may
/// be read-only, and goes away with the host's.
pub fn top_mount(dev: &Path, uuid: &str) -> Result<(PathBuf, bool), Error> {
    let dev = std::fs::canonicalize(dev)?;
    let info = std::fs::read_to_string("/proc/self/mountinfo")?;
    let target = PathBuf::from(format!("/run/abb-agent/top-{uuid}"));
    let container = std::env::var_os("ABB_AGENT_CONTAINER").is_some_and(|v| !v.is_empty() && v != "0");
    let is_dev = |source: &str| std::fs::canonicalize(source).is_ok_and(|p| p == dev);
    if let Some(top) = mounted_top(&info, is_dev, container.then_some(target.as_path())) {
        return Ok((top, false));
    }
    std::fs::create_dir_all(&target)?;
    let c = |s: &str| CString::new(s).unwrap();
    let (src, tgt) = (c(&dev.to_string_lossy()), c(&target.to_string_lossy()));
    let rc = unsafe {
        libc::mount(
            src.as_ptr(),
            tgt.as_ptr(),
            c("btrfs").as_ptr(),
            libc::MS_NOATIME,
            c("subvolid=5").as_ptr() as *const libc::c_void,
        )
    };
    if rc != 0 {
        return Err(Error::Io(std::io::Error::last_os_error()));
    }
    Ok((target, true))
}

/// Where the top level of a btrfs device (`is_dev` its source) is mounted; `only`: there or nowhere.
fn mounted_top(mountinfo: &str, is_dev: impl Fn(&str) -> bool, only: Option<&Path>) -> Option<PathBuf> {
    mountinfo.lines().find_map(|l| {
        let (a, b) = l.split_once(" - ")?;
        let f: Vec<&str> = a.split(' ').collect();
        let g: Vec<&str> = b.split(' ').collect();
        if g.len() < 2 || g[0] != "btrfs" || f.len() < 5 || f[3] != "/" {
            return None;
        }
        let target = PathBuf::from(f[4].replace("\\040", " "));
        (only.is_none_or(|o| o == target) && is_dev(g[1])).then_some(target)
    })
}

/// `run_name`: name of this run's snapshot directory (e.g. "20261020T1530").
/// `exclude`: patterns of subvolume paths (from the top level) to leave out of the image.
/// `exclude_dirs`: subvolumes (by mount path, e.g. the agent's own state) always left out, if
/// they belong to this filesystem.
/// `before_snapshot` is called with the subvolumes that will be left out, before the snapshots
/// are taken (so that what it writes ends up in the image).
/// Waits before each new attempt of [`prepare`] after the filesystem changed under it.
const PREPARE_RETRY: [u64; 5] = [15, 30, 60, 120, 240];

/// Snapshots the volume and builds the plan (see [`Prepared`]). The trees not covered by the
/// snapshots (root, extent, csum, …) are read from the device while btrfs keeps committing:
/// on a busy filesystem (right after boot, a package upgrade) a node read may already have
/// been reused by a later transaction. That is transient, so the run's snapshots are dropped
/// and everything is redone after a pause, up to `PREPARE_RETRY.len()` times, before failing.
pub fn prepare(
    dev: &Path,
    uuid: &str,
    run_name: &str,
    exclude: &[String],
    exclude_dirs: &[PathBuf],
    before_snapshot: &mut dyn FnMut(&[PathBuf]),
) -> Result<Prepared, Error> {
    let mut attempt = 0;
    loop {
        let r = prepare_once(dev, uuid, run_name, exclude, exclude_dirs, before_snapshot);
        if r.is_err() {
            // `prepare_once` returns early on errors: its snapshots and mount are still there.
            if let Err(e) = remove_run(dev, uuid, run_name) {
                eprintln!("removing the snapshots of the failed attempt: {e}");
            }
        }
        match r {
            Err(e @ Error::Changed { .. }) if attempt < PREPARE_RETRY.len() => {
                let wait = PREPARE_RETRY[attempt];
                attempt += 1;
                eprintln!("{e}: the filesystem is busy, new attempt ({attempt}/{}) in {wait}s", PREPARE_RETRY.len());
                std::thread::sleep(Duration::from_secs(wait));
            }
            r => {
                if r.is_ok() && attempt > 0 {
                    eprintln!("prepared at attempt {}", attempt + 1);
                }
                return r;
            }
        }
    }
}

/// Deletes the snapshots of run `run_name` and unmounts the volume root if the agent mounted it.
fn remove_run(dev: &Path, uuid: &str, run_name: &str) -> Result<(), Error> {
    let (top, mounted_by_us) = top_mount(dev, uuid)?;
    // A root left mounted by the failed attempt is found as "already mounted": it is ours anyway.
    let ours = mounted_by_us || top == Path::new(&format!("/run/abb-agent/top-{uuid}"));
    let run = top.join(SNAP_DIR).join(run_name);
    let result = (|| -> Result<(), Error> {
        let Ok(rd) = std::fs::read_dir(&run) else { return Ok(()) };
        let mut names: Vec<String> = rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect();
        names.sort();
        for n in &names {
            snapshot::destroy(&run, n)?;
        }
        std::fs::remove_dir(&run)?;
        let _ = std::fs::remove_dir(top.join(SNAP_DIR));
        Ok(())
    })();
    if ours {
        top_unmount(&top);
    }
    result
}

fn prepare_once(
    dev: &Path,
    uuid: &str,
    run_name: &str,
    exclude: &[String],
    exclude_dirs: &[PathBuf],
    before_snapshot: &mut dyn FnMut(&[PathBuf]),
) -> Result<Prepared, Error> {
    let t = Instant::now();
    let (top, mounted_by_us) = top_mount(dev, uuid)?;
    if let Err(e) = snapshot::wait_deletions(&top, std::time::Duration::from_secs(30 * 60)) {
        if mounted_by_us {
            top_unmount(&top);
        }
        return Err(e);
    }
    let run_dir = top.join(SNAP_DIR).join(run_name);
    std::fs::create_dir_all(&run_dir)?;

    snapshot::sync(&top)?;
    let fs = Filesystem::open(dev)?;
    let subvols = snapshot::list_subvolumes(&fs, &top)?;
    let mut patterns = exclude.to_vec();
    for dir in exclude_dirs {
        use std::os::unix::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(dir) else { continue };
        for s in subvols.iter().filter(|s| !s.path.starts_with(SNAP_DIR)) {
            if std::fs::metadata(top.join(&s.path)).is_ok_and(|t| t.dev() == m.dev() && t.ino() == m.ino()) {
                patterns.push(s.path.to_string_lossy().into_owned());
            }
        }
    }
    let exclude = &patterns[..];
    let leaving: Vec<PathBuf> = exclude::matching(&subvols, Path::new(SNAP_DIR), exclude).into_iter().map(|s| s.path).collect();
    before_snapshot(&leaving);
    // Read-only subvolumes left out (e.g. btrbk's snapshots) do not change: they need no
    // snapshot of their own, and every snapshot costs a commit and metadata rewritten. If one
    // is deleted meanwhile, its nodes fail verification and the backup is retried.
    const ROOT_SUBVOL_RDONLY: u64 = 1;
    let read_only: Vec<u64> = fs
        .root_items()?
        .into_iter()
        .filter(|(_, d)| u64_at(d, 208) & ROOT_SUBVOL_RDONLY != 0)
        .map(|(id, _)| id)
        .collect();
    let frozen: Vec<u64> = subvols
        .iter()
        .filter(|s| leaving.contains(&s.path) && read_only.contains(&s.id))
        .map(|s| s.id)
        .collect();
    let mut sources: Vec<(u64, PathBuf, String)> = vec![(TOPLEVEL_ID, top.clone(), "5.toplevel".into())];
    for s in subvols.iter().filter(|s| !s.path.starts_with(SNAP_DIR) && !frozen.contains(&s.id)) {
        let name = format!("{}.{}", s.id, s.path.to_string_lossy().replace('/', "_"));
        sources.push((s.id, top.join(&s.path), name));
    }
    let mut unpinned_ids = Vec::new();
    let mut unpinned = Vec::new();
    for (id, path, name) in &sources {
        match snapshot::create_readonly(path, &run_dir, name) {
            Ok(()) => {}
            // A subvolume with an active swapfile cannot be snapshotted.
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                unpinned_ids.push(*id);
                unpinned.push(path.clone());
            }
            Err(e) => return Err(e),
        }
    }
    let run_prefix = Path::new(SNAP_DIR).join(run_name);
    // btrfs drops the deleted-but-open files of a new snapshot right after committing it
    // (`btrfs_orphan_cleanup` in `create_snapshot`), in the next transaction: until that is
    // committed the snapshot is not final, and the blocks the cleanup frees can be reused while
    // the backup reads them (pc-casa, 2026-10-23: a node of generation N+2 in place of N's).
    // Commit, and check that none of this run's snapshots still holds orphan items.
    let mut tries = 0;
    let (mut fs, after) = loop {
        snapshot::sync(&top)?;
        let fs = Filesystem::open(dev)?;
        let after = snapshot::list_subvolumes(&fs, &top)?;
        let mut pending = Vec::new();
        for s in after.iter().filter(|s| s.path.starts_with(&run_prefix)) {
            // A node that cannot be read yet is still being rewritten: not final either.
            if capture::has_orphans(&fs, s.id).unwrap_or(true) {
                pending.push(s.id);
            }
        }
        tries += 1;
        if pending.is_empty() || tries == 30 {
            if tries > 1 {
                eprintln!("snapshots final after {tries} commits (btrfs was dropping deleted files from them)");
            }
            if !pending.is_empty() {
                eprintln!("btrfs has not finished dropping deleted files from snapshots {pending:?}: the backup may fail if it reuses their blocks");
            }
            break (fs, after);
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let snapshot_time = t.elapsed();

    // Generation just committed: from here on we work on it only.
    let items = fs.root_items()?;
    let mut pinned = Vec::new();
    let mut snap_ids = Vec::new();
    let mut ours = frozen.clone();
    for s in &after {
        if let Ok(rest) = s.path.strip_prefix(&run_prefix) {
            let src: u64 = rest
                .to_string_lossy()
                .split('.')
                .next()
                .and_then(|x| x.parse().ok())
                .ok_or_else(|| Error::Format(format!("snapshot with unexpected name: {}", s.path.display())))?;
            let otransid = items
                .iter()
                .find(|(i, d)| *i == s.id && d.len() >= 311)
                .map(|(_, d)| u64_at(d, 303))
                .ok_or_else(|| Error::Format(format!("ROOT_ITEM of {} missing or without otransid", s.id)))?;
            pinned.push(Pinned { subvol: src, snapshot_transid: otransid });
            snap_ids.push(s.id);
            ours.push(s.id);
        } else if s.path.starts_with(SNAP_DIR) {
            ours.push(s.id);
        }
    }
    let tc = Instant::now();
    let mut cap = capture::capture(&fs, &pinned, &ours, &unpinned_ids)?;
    let capture_time = tc.elapsed();
    let tm = Instant::now();
    // From here on the global trees (extent, csum, …) are read from the capture only.
    fs.use_capture(cap.nodes.clone());
    let mut map = UsedMap::build(&fs)?;
    // Data written while the snapshots were being taken may belong to a subvolume already
    // snapshotted and then be freed during the upload, whatever the trees say about it: every
    // data extent allocated since the first snapshot is captured too (a few MB at most).
    if let Some(first) = pinned.iter().map(|p| p.snapshot_transid).min() {
        let mut extra = 0u64;
        for r in map.ranges.iter().filter(|r| r.kind == Kind::Data && r.generation >= first) {
            if !cap.data.contains_key(&r.logical) {
                let mut buf = vec![0u8; r.len as usize];
                fs.read_at(&mut buf, r.physical)?;
                cap.data_bytes += r.len;
                cap.data.insert(r.logical, buf);
                extra += 1;
            }
        }
        let last = pinned.iter().map(|p| p.snapshot_transid).max().unwrap_or(first);
        eprintln!("snapshots in transactions {first}..{last}, generation {}: {extra} recent data extents captured", fs.sb.generation);
    }
    let map_time = tm.elapsed();
    let te = Instant::now();
    let mut excluded = Vec::new();
    if !exclude.is_empty() {
        let data = map.ranges.iter().filter(|r| r.kind == Kind::Data).map(|r| (r.logical, r.len));
        match exclude::plan(&fs, &after, &pinned, &snap_ids, Path::new(SNAP_DIR), exclude, data) {
            Ok(Some(ex)) => {
                // The edited nodes are sent instead of the ones on disk.
                let mut nodes = (*cap.nodes).clone();
                nodes.extend(ex.nodes.iter().map(|(k, v)| (*k, v.clone())));
                cap.nodes = Arc::new(nodes);
                fs.use_capture(cap.nodes.clone());
                map.apply_exclusion(&ex.data, &ex.nodes);
                excluded = ex.subvolumes;
            }
            Ok(None) => {}
            // Better a bigger backup than none: keep everything.
            Err(e) => eprintln!("cannot leave subvolumes out ({e}): they are backed up too"),
        }
    }
    eprintln!(
        "timing: snapshots {:.1}s, capture {:.1}s, used map {:.1}s, exclusion {:.1}s",
        snapshot_time.as_secs_f64(),
        capture_time.as_secs_f64(),
        map_time.as_secs_f64(),
        te.elapsed().as_secs_f64()
    );
    Ok(Prepared { fs, cap, map, top, run_dir, unpinned, excluded, snapshot_time, mounted_by_us })
}

/// Deletes agent snapshots left over from previous runs: an interrupted backup, or a system
/// restored from an image (which contains the snapshots of the run it was taken in). Must be
/// called with no backup in progress. Returns how many snapshots were deleted.
pub fn remove_stale(dev: &Path, uuid: &str) -> Result<usize, Error> {
    let (top, mounted_by_us) = top_mount(dev, uuid)?;
    let base = top.join(SNAP_DIR);
    let mut removed = 0;
    let result = (|| -> Result<(), Error> {
        let Ok(runs) = std::fs::read_dir(&base) else { return Ok(()) };
        for run in runs {
            let run = run?.path();
            if !run.is_dir() {
                continue;
            }
            let mut names: Vec<String> = std::fs::read_dir(&run)?
                .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect();
            names.sort();
            for n in &names {
                snapshot::destroy(&run, n)?;
                removed += 1;
            }
            std::fs::remove_dir(&run)?;
        }
        let _ = std::fs::remove_dir(&base);
        Ok(())
    })();
    if mounted_by_us {
        let c = CString::new(top.to_string_lossy().as_bytes()).unwrap();
        unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
        let _ = std::fs::remove_dir(&top);
    }
    result.map(|_| removed)
}

/// Unmounts a top level mounted by [`top_mount`].
pub fn top_unmount(top: &Path) {
    let c = CString::new(top.to_string_lossy().as_bytes()).unwrap();
    unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
    let _ = std::fs::remove_dir(top);
}

impl Prepared {
    /// Deletes this run's snapshots and unmounts the volume root if mounted here. Goes on after
    /// an error (the root is always unmounted) and returns the first one.
    pub fn cleanup(self) -> Result<(), Error> {
        let mut first: Option<Error> = None;
        match std::fs::read_dir(&self.run_dir) {
            Ok(rd) => {
                let mut names: Vec<String> =
                    rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect();
                names.sort();
                for n in &names {
                    if let Err(e) = snapshot::destroy(&self.run_dir, n) {
                        first.get_or_insert(e);
                    }
                }
                if let Err(e) = std::fs::remove_dir(&self.run_dir) {
                    first.get_or_insert(e.into());
                }
            }
            Err(e) => {
                first.get_or_insert(e.into());
            }
        }
        let _ = std::fs::remove_dir(self.top.join(SNAP_DIR));
        if self.mounted_by_us {
            let c = CString::new(self.top.to_string_lossy().as_bytes()).unwrap();
            unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
            let _ = std::fs::remove_dir(&self.top);
        }
        first.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_uses_only_the_agents_own_mount_of_the_top_level() {
        const INFO: &str = "\
500 400 0:55 / / rw - overlay overlay rw
501 500 0:31 /@ /host rw - btrfs /dev/zz1 rw
502 501 0:32 / /host/mnt/my\\040pool ro - btrfs /dev/zz1 rw
503 500 0:33 / /mnt/other rw - btrfs /dev/zz2 rw
";
        let top = |info: &str, only: Option<&str>| mounted_top(info, |s| s == "/dev/zz1", only.map(Path::new));
        let ours = "/run/abb-agent/top-u";
        // On a host: whichever is mounted. A subvolume is not the top level.
        assert_eq!(top(INFO, None), Some(PathBuf::from("/host/mnt/my pool")));
        assert_eq!(top(INFO, Some(ours)), None);
        // Left by a failed attempt: found again, not mounted over.
        let left = format!("{INFO}504 500 0:32 / {ours} rw - btrfs /dev/zz1 rw\n");
        assert_eq!(top(&left, Some(ours)), Some(PathBuf::from(ours)));
    }
}
