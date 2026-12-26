//! Active swapfiles: their subvolume cannot be snapshotted, and what they hold is of no use in
//! a backup. Their extents are sent as unused (they read as zeros in the image), except the
//! swap header, which does not change while the swap is in use: the restored file can be
//! activated as it is.

use crate::capture::Capture;
use crate::disk::*;
use crate::usedmap::UsedMap;
use crate::{Error, Filesystem};
use std::collections::HashSet;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const EXTENT_DATA_KEY: u8 = 108;
const FILE_EXTENT_INLINE: u8 = 0;

/// The paths of the active swapfiles in the text of `/proc/swaps`.
fn parse(swaps: &str) -> Vec<PathBuf> {
    swaps
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (path, kind) = (f.next()?, f.next()?);
            (kind == "file").then(|| unescape(path))
        })
        .collect()
}

/// Undoes the octal escapes of `/proc` (`\040` for a space).
fn unescape(s: &str) -> PathBuf {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| b.get(i + 1..i + 4)).flatten();
        match code.and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 8).ok()) {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// Active swapfiles in the subvolume mounted or reachable at `subvol`: (inode, path).
fn active(subvol: &Path) -> Vec<(u64, PathBuf)> {
    // Every subvolume has a device number of its own, the same through all its mounts.
    let Ok(dev) = std::fs::metadata(subvol).map(|m| m.dev()) else { return Vec::new() };
    let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    parse(&swaps)
        .into_iter()
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?;
            (m.dev() == dev).then(|| (m.ino(), p))
        })
        .collect()
}

/// Leaves out of the image the contents of the active swapfiles in subvolume `id`, reachable at
/// `path`. Returns true if nothing else in it has data outside the (captured) metadata: the
/// image of the subvolume is then consistent even without a snapshot.
pub fn leave_out(fs: &Filesystem, cap: &mut Capture, map: &mut UsedMap, id: u64, path: &Path) -> Result<bool, Error> {
    let files = active(path);
    if files.is_empty() {
        return Ok(false);
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let header_len = page.max(fs.sb.sectorsize as u64);
    let (mut extents, mut headers, mut others) = (HashSet::new(), Vec::new(), false);
    let (root, generation) = fs.tree_root(id)?;
    fs.walk(root, generation, &mut |_, key, item| {
        // Inline data is in the metadata; a hole has no extent.
        if key.kind != EXTENT_DATA_KEY || item.len() < 53 || item[20] == FILE_EXTENT_INLINE || u64_at(item, 21) == 0 {
            return Ok(());
        }
        if !files.iter().any(|f| f.0 == key.objectid) {
            others = true;
            return Ok(());
        }
        let extent = u64_at(item, 21);
        extents.insert(extent);
        if key.offset == 0 {
            headers.push((extent, u64_at(item, 37), header_len.min(u64_at(item, 45))));
        }
        Ok(())
    })?;
    // Read now: like the rest of the subvolume, no snapshot protects it.
    for &(extent, offset, len) in &headers {
        let mut buf = vec![0u8; len as usize];
        fs.read_at(&mut buf, fs.physical(extent)?[0] + offset)?;
        cap.data_bytes += len;
        cap.data.insert(extent + offset, buf);
    }
    let before = map.stats.physical_bytes;
    map.leave_out_swap(&extents, &headers);
    for (_, p) in &files {
        eprintln!("active swapfile {}: contents left out", p.display());
    }
    eprintln!("swap left out: {:.1} MiB", (before - map.stats.physical_bytes) as f64 / (1u64 << 20) as f64);
    Ok(!others)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_swaps() {
        let text = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                    /dev/nvme0n1p3                          partition\t8388604\t\t0\t\t-2\n\
                    /swap/swapfile                          file\t\t524284\t\t524000\t\t-1\n\
                    /my\\040swap/a\\134b                    file\t\t524284\t\t0\t\t-3\n";
        assert_eq!(parse(text), [PathBuf::from("/swap/swapfile"), PathBuf::from("/my swap/a\\b")]);
        assert_eq!(unescape("/x\\04"), PathBuf::from("/x\\04"));
        assert!(parse("").is_empty());
    }
}
