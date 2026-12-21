//! Fingerprints for incrementals (CBT): one 64-bit value per 64 KiB block of the volume, which
//! changes if and only if the used content of the block changes.
//!
//! Data is not re-read: checksummed data uses the checksums from the csum tree; for metadata
//! nodes the address and allocation transaction are enough (a btrfs node is never modified in
//! place, except by a change of checksum type: see `tree_part`); only data without checksums
//! (NOCOW files, preallocated extents never written) is read and run through crc32c. This way
//! in-place writes (NOCOW, preallocated) are detected too, unlike a comparison based on
//! generations alone.

use crate::capture::Capture;
use crate::disk::*;
use crate::usedmap::{Kind, UsedMap};
use crate::{Error, Filesystem};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::Path;

pub const BLOCK: u64 = 64 * 1024;
/// Fingerprint of blocks that must always be resent (superblock, first MiB of the volume).
pub const ALWAYS: u64 = u64::MAX;

const CSUM_TREE_OBJECTID: u64 = 7;
const EXTENT_CSUM_OBJECTID: u64 = u64::MAX - 9;
const EXTENT_CSUM_KEY: u8 = 128;
const MAGIC: &[u8; 8] = b"ABBCBT01";
/// Format 2: the header is followed by the owner (u32 length, bytes).
const MAGIC2: &[u8; 8] = b"ABBCBT02";
/// Tags the contributions of sectors without checksums, which are computed from the content.
const UNCOVERED: u64 = 1 << 40;

/// 0 = unused block.
pub struct Digests {
    pub table: Vec<u64>,
    /// Data sectors covered by checksums (bitset over physical sectors); empty for tables
    /// loaded from file, which are only used for comparison.
    covered: Vec<u64>,
    sector: u64,
    /// Checksum type of the filesystem (crc32c for tables without `covered`, never verified).
    csum_type: CsumType,
}

fn mix(x: u64) -> u64 {
    // splitmix64
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Contribution of tree node `r` to block `block`, if the node lies in it. A node not aligned
/// to the node size (btrfs-convert of old, BTRFS_FS_UNALIGNED_TREE_BLOCK) can straddle two
/// blocks: it counts in both, or a change in the second would go unseen. The checksum type
/// counts too (nothing for crc32c): a change of type rewrites every node in place, at the same
/// address and generation.
fn tree_part(r: &crate::usedmap::Range, block: u64, csum_type: CsumType) -> Option<u64> {
    let tag = match csum_type {
        CsumType::Crc32c => 0,
        t => mix(t as u64),
    };
    (r.physical / BLOCK <= block && (r.physical + r.len - 1) / BLOCK >= block)
        .then(|| mix(r.physical ^ mix(r.logical ^ mix(r.generation ^ r.salt ^ tag))))
}

/// Value of a data checksum in the fingerprints: crc32c as it is, a wider checksum by its first
/// 8 bytes without the UNCOVERED bit, so that it never matches a sector without checksums.
fn csum_value(c: &[u8]) -> u64 {
    match c.len() {
        4 => u32::from_le_bytes(c.try_into().unwrap()) as u64,
        _ => u64::from_le_bytes(c[..8].try_into().unwrap()) & !UNCOVERED,
    }
}

/// A checksum as usually written: crc32c and xxhash64 as numbers (stored little-endian),
/// sha256 and blake2b as their bytes.
fn hex(csum_type: CsumType, c: &[u8]) -> String {
    match csum_type {
        CsumType::Sha256 | CsumType::Blake2b => c.iter().map(|b| format!("{b:02x}")).collect(),
        _ => c.iter().rev().map(|b| format!("{b:02x}")).collect(),
    }
}

impl Digests {
    fn add(&mut self, physical: u64, value: u64) {
        let i = (physical / BLOCK) as usize;
        if self.table[i] != ALWAYS {
            // Sum: independent of the order in which contributions arrive.
            self.table[i] = self.table[i].wrapping_add(mix(physical ^ mix(value)));
        }
    }

    pub fn compute(fs: &Filesystem, cap: &Capture, map: &UsedMap) -> Result<Digests, Error> {
        let sector = fs.sb.sectorsize as u64;
        let nsect = fs.sb.total_bytes.div_ceil(sector) as usize;
        let csum_type = fs.sb.csum_type;
        let mut d = Digests {
            table: vec![0; fs.sb.total_bytes.div_ceil(BLOCK) as usize],
            covered: vec![0u64; nsect.div_ceil(64)],
            sector,
            csum_type,
        };

        for r in &map.ranges {
            match r.kind {
                Kind::Reserved => {
                    for b in r.physical / BLOCK..=(r.physical + r.len - 1) / BLOCK {
                        d.table[b as usize] = ALWAYS;
                    }
                }
                Kind::Tree => {
                    for b in r.physical / BLOCK..=(r.physical + r.len - 1) / BLOCK {
                        let t = &mut d.table[b as usize];
                        if *t != ALWAYS {
                            *t = t.wrapping_add(tree_part(r, b, csum_type).unwrap_or(0));
                        }
                    }
                }
                Kind::Data => {}
            }
        }

        // Checksum leaves, then their items in parallel: every data sector adds its checksum to
        // its block (a commutative sum, so the order does not matter).
        let (csum_root, csum_gen) = fs.tree_root(CSUM_TREE_OBJECTID)?;
        let mut leaves = Vec::new();
        fs.walk_parallel(&[(csum_root, csum_gen)], &mut |node| {
            Ok(match node.header.level {
                0 => {
                    leaves.push((node.header.bytenr, node.header.generation));
                    Vec::new()
                }
                1 => {
                    leaves.extend(node.ptrs().map(|(_, c, g)| (c, g)));
                    Vec::new()
                }
                _ => node.ptrs().map(|(_, c, g)| (c, g)).collect(),
            })
        })?;
        let table: Vec<AtomicU64> = std::mem::take(&mut d.table).into_iter().map(AtomicU64::new).collect();
        let covered: Vec<AtomicU64> = std::mem::take(&mut d.covered).into_iter().map(AtomicU64::new).collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 16);
        let per = leaves.len().div_ceil(threads).max(1);
        std::thread::scope(|sc| -> Result<(), Error> {
            let workers: Vec<_> = leaves
                .chunks(per)
                .map(|part| {
                    let (table, covered) = (&table, &covered);
                    sc.spawn(move || -> Result<(), Error> {
                        let x = &map.excluded_data;
                        for &(leaf, generation) in part {
                            let node = fs.read_node(leaf, generation)?;
                            for (key, data) in node.items() {
                                if key.objectid != EXTENT_CSUM_OBJECTID || key.kind != EXTENT_CSUM_KEY {
                                    continue;
                                }
                                if data.len() % csum_type.size() != 0 {
                                    return Err(Error::Format(format!("csum item at {} of {} bytes", key.offset, data.len())));
                                }
                                let ch = fs.chunk_of(key.offset)?;
                                // Checksums of data left out of the image do not count.
                                let mut xi = x.partition_point(|d| d.0 + d.1 <= key.offset);
                                for (k, c) in data.chunks_exact(csum_type.size()).enumerate() {
                                    let logical = key.offset + k as u64 * sector;
                                    while x.get(xi).is_some_and(|d| d.0 + d.1 <= logical) {
                                        xi += 1;
                                    }
                                    if x.get(xi).is_some_and(|d| d.0 <= logical) {
                                        continue;
                                    }
                                    let ch = if logical < ch.logical + ch.length { ch } else { fs.chunk_of(logical)? };
                                    let csum = csum_value(c);
                                    for st in &ch.stripes {
                                        let phys = st + (logical - ch.logical);
                                        let t = &table[(phys / BLOCK) as usize];
                                        if t.load(Ordering::Relaxed) != ALWAYS {
                                            t.fetch_add(mix(phys ^ mix(csum)), Ordering::Relaxed);
                                        }
                                        let s = (phys / sector) as usize;
                                        covered[s / 64].fetch_or(1 << (s % 64), Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Ok(())
                    })
                })
                .collect();
            for w in workers {
                w.join().expect("digest worker panicked")?;
            }
            Ok(())
        })?;
        d.table = table.into_iter().map(AtomicU64::into_inner).collect();
        d.covered = covered.into_iter().map(AtomicU64::into_inner).collect();

        // Data without checksums: crc32c of the content, sector by sector.
        let mut buf = Vec::new();
        for r in map.ranges.iter().filter(|r| r.kind == Kind::Data) {
            let first = r.physical / sector;
            let n = r.len / sector;
            let uncovered: Vec<u64> =
                (first..first + n).filter(|&s| !d.is_covered(s)).collect();
            if uncovered.is_empty() {
                continue;
            }
            let content: &[u8] = match cap.data.get(&r.logical) {
                Some(c) if c.len() as u64 >= r.len => c,
                Some(c) => {
                    return Err(Error::Format(format!("captured extent at {} is {} bytes, not {}", r.logical, c.len(), r.len)));
                }
                None => {
                    buf.resize(r.len as usize, 0);
                    fs.read_at(&mut buf, r.physical)?;
                    &buf
                }
            };
            for s in uncovered {
                let o = ((s - first) * sector) as usize;
                let crc = crc32c::crc32c(&content[o..o + sector as usize]) as u64;
                d.add(s * sector, crc | UNCOVERED);
            }
        }

        // A used block must never have fingerprint 0.
        for r in &map.ranges {
            for b in r.physical / BLOCK..=(r.physical + r.len - 1) / BLOCK {
                if d.table[b as usize] == 0 {
                    d.table[b as usize] = 1;
                }
            }
        }
        Ok(d)
    }

    /// Table computed elsewhere (e.g. ext, from the data read while sending).
    pub fn from_table(table: Vec<u64>) -> Digests {
        Digests { table, covered: Vec::new(), sector: 0, csum_type: CsumType::Crc32c }
    }

    fn is_covered(&self, s: u64) -> bool {
        self.covered[s as usize / 64] & (1 << (s % 64)) != 0
    }

    /// Re-checks the bytes about to be sent for block `block` (`data`, at offset
    /// `block * BLOCK` in the volume, `BLOCK` long or up to the end of the volume): recomputes
    /// the fingerprint from the data and compares it with the one derived from the btrfs
    /// checksums. This way every checksummed data sector is verified against the csum tree (a
    /// read error, a block corrupted on disk or changed under the snapshot does not end up in
    /// the backup). Metadata nodes are already verified by `fill_window`.
    pub fn verify_block(&self, map: &UsedMap, block: usize, data: &[u8]) -> Result<(), Error> {
        let expected = self.table[block];
        if self.covered.is_empty() || expected == ALWAYS || expected == 0 {
            return Ok(());
        }
        let start = block as u64 * BLOCK;
        let end = start + data.len() as u64;
        let mut sum = 0u64;
        let first = map.ranges.partition_point(|r| r.physical + r.len <= start.saturating_sub(128 << 20));
        for r in &map.ranges[first..] {
            if r.physical >= end {
                break;
            }
            match r.kind {
                Kind::Tree => {
                    sum = sum.wrapping_add(tree_part(r, block as u64, self.csum_type).unwrap_or(0));
                }
                Kind::Data => {
                    let (rs, re) = (r.physical.max(start), (r.physical + r.len).min(end));
                    let mut p = rs;
                    while p < re {
                        let o = (p - start) as usize;
                        let s = &data[o..o + self.sector as usize];
                        let v = if self.is_covered(p / self.sector) {
                            csum_value(&self.csum_type.compute(s)[..self.csum_type.size()])
                        } else {
                            crc32c::crc32c(s) as u64 | UNCOVERED
                        };
                        sum = sum.wrapping_add(mix(p ^ mix(v)));
                        p += self.sector;
                    }
                }
                _ => {}
            }
        }
        if sum == 0 {
            sum = 1;
        }
        if sum != expected {
            return Err(Error::Format(format!(
                "data of the block at {start} does not match the btrfs checksums"
            )));
        }
        Ok(())
    }

    /// Explains a failed `verify_block`, for the log: each range of the block with its extent in
    /// the backed-up transaction and the trees referencing it there, and for every data sector
    /// whether it is covered by a checksum and whether the device still holds what was read.
    pub fn explain_block(&self, fs: &Filesystem, cap: &Capture, map: &UsedMap, block: usize, data: &[u8]) -> String {
        let start = block as u64 * BLOCK;
        let end = start + data.len() as u64;
        let mut out = format!("block at {start} ({} bytes), generation {}:", data.len(), fs.sb.generation);
        let mut now = vec![0u8; data.len()];
        let reread = fs.read_at(&mut now, start).is_ok();
        let first = map.ranges.partition_point(|r| r.physical + r.len <= start.saturating_sub(128 << 20));
        let ranges: Vec<_> = map.ranges[first..].iter().take_while(|r| r.physical < end).filter(|r| r.physical + r.len > start).collect();
        // Checksums in the backed-up transaction of the data sectors of the block, by physical sector.
        let (t, size) = (self.csum_type, self.csum_type.size());
        let mut expected = std::collections::HashMap::new();
        if let Ok((root, generation)) = fs.tree_root(CSUM_TREE_OBJECTID) {
            let _ = fs.walk(root, generation, &mut |_, key, item| {
                if key.objectid != EXTENT_CSUM_OBJECTID || key.kind != EXTENT_CSUM_KEY {
                    return Ok(());
                }
                for (k, c) in item.chunks_exact(size).enumerate() {
                    let logical = key.offset + k as u64 * self.sector;
                    for r in ranges.iter().filter(|r| r.kind == Kind::Data && logical >= r.logical && logical < r.logical + r.len) {
                        let p = r.physical + (logical - r.logical);
                        if p >= start && p < end {
                            expected.insert(p, c.to_vec());
                        }
                    }
                }
                Ok(())
            });
        }
        let mut logicals = Vec::new();
        for r in ranges {
            out += &format!(
                "\n  {:?} physical {} logical {} len {} generation {}{}",
                r.kind,
                r.physical,
                r.logical,
                r.len,
                r.generation,
                if cap.data.contains_key(&r.logical) { " captured" } else { "" }
            );
            if r.kind != Kind::Data {
                continue;
            }
            logicals.push(r.logical);
            let (rs, re) = (r.physical.max(start), (r.physical + r.len).min(end));
            let mut p = rs;
            while p < re {
                let o = (p - start) as usize;
                let sent = &t.compute(&data[o..o + self.sector as usize])[..size];
                let disk = &t.compute(&now[o..o + self.sector as usize])[..size];
                out += &format!(
                    "\n    sector {p}: {} {} {}{}",
                    match expected.get(&p) {
                        Some(e) if e == sent => "csum ok".to_string(),
                        Some(e) => format!("csum {} MISMATCH", hex(t, e)),
                        None if self.is_covered(p / self.sector) => "csum not found".to_string(),
                        None => "no csum".to_string(),
                    },
                    t.name(),
                    hex(t, sent),
                    if !reread { ", re-read failed".to_string() } else if disk != sent { format!(", now {} on disk", hex(t, disk)) } else { String::new() }
                );
                p += self.sector;
            }
        }
        // References of those extents in the backed-up transaction (inline and keyed).
        if let Ok((root, generation)) = fs.tree_root(EXTENT_TREE_OBJECTID) {
            let mut refs: Vec<String> = Vec::new();
            let _ = fs.walk(root, generation, &mut |_, key, item| {
                if !logicals.contains(&key.objectid) {
                    return Ok(());
                }
                match key.kind {
                    EXTENT_ITEM_KEY if item.len() >= 24 => {
                        refs.push(format!("{}: extent refs {} generation {} flags {}", key.objectid, u64_at(item, 0), u64_at(item, 8), u64_at(item, 16)));
                        let mut o = 24;
                        while o < item.len() {
                            let t = item[o];
                            o += 1;
                            match t {
                                178 if o + 28 <= item.len() => {
                                    refs.push(format!("{}:   root {} inode {} offset {} count {}", key.objectid, u64_at(item, o), u64_at(item, o + 8), u64_at(item, o + 16), u32::from_le_bytes(item[o + 24..o + 28].try_into().unwrap())));
                                    o += 28;
                                }
                                184 if o + 12 <= item.len() => {
                                    refs.push(format!("{}:   shared by leaf {}", key.objectid, u64_at(item, o)));
                                    o += 12;
                                }
                                172 | 176 | 182 if o + 8 <= item.len() => {
                                    refs.push(format!("{}:   ref type {t} {}", key.objectid, u64_at(item, o)));
                                    o += 8;
                                }
                                _ => break,
                            }
                        }
                    }
                    178 if item.len() >= 24 => refs.push(format!("{}:   root {} inode {} offset {}", key.objectid, u64_at(item, 0), u64_at(item, 8), u64_at(item, 16))),
                    184 => refs.push(format!("{}:   shared by leaf {}", key.objectid, key.offset)),
                    _ => {}
                }
                Ok(())
            });
            for r in refs {
                out += &format!("\n  {r}");
            }
        }
        out
    }

    /// What the blocks changed since `prev` hold, for the log: bytes of tree nodes by tree
    /// (owner) and of data by subvolume, from the extent references.
    pub fn change_report(&self, prev: &Digests, fs: &Filesystem, map: &UsedMap) -> String {
        let changed = |b: u64| self.changed(prev, b as usize) && self.used(b as usize);
        let mut trees: std::collections::BTreeMap<u64, u64> = Default::default();
        let mut data: std::collections::HashMap<u64, u64> = Default::default();
        let (mut blocks, mut tree_only, mut data_only) = (0u64, 0u64, 0u64);
        let mut kinds: std::collections::HashMap<u64, (bool, bool)> = Default::default();
        for r in &map.ranges {
            let (b0, b1) = (r.physical / BLOCK, (r.physical + r.len - 1) / BLOCK);
            let hit = (b0..=b1).filter(|&b| changed(b)).count() as u64;
            if hit == 0 {
                continue;
            }
            for b in (b0..=b1).filter(|&b| changed(b)) {
                let k = kinds.entry(b).or_default();
                match r.kind {
                    Kind::Tree => k.0 = true,
                    Kind::Data => k.1 = true,
                    Kind::Reserved => {}
                }
            }
            match r.kind {
                Kind::Tree => {
                    let owner = fs.read_node(r.logical, 0).map_or(0, |n| n.header.owner);
                    *trees.entry(owner).or_default() += r.len;
                }
                Kind::Data => *data.entry(r.logical).or_default() += r.len.min(hit * BLOCK),
                Kind::Reserved => {}
            }
        }
        for (t, d) in kinds.values() {
            blocks += 1;
            match (t, d) {
                (true, false) => tree_only += 1,
                (false, true) => data_only += 1,
                _ => {}
            }
        }
        // Data bytes by subvolume, from the extent items (shared extents counted apart).
        let mut by_root: std::collections::BTreeMap<String, u64> = Default::default();
        if let Ok((root, generation)) = fs.tree_root(EXTENT_TREE_OBJECTID) {
            let _ = fs.walk(root, generation, &mut |_, key, item| {
                if key.kind != EXTENT_ITEM_KEY || item.len() < 25 {
                    return Ok(());
                }
                let Some(&bytes) = data.get(&key.objectid) else { return Ok(()) };
                let who = match item[24] {
                    178 if item.len() >= 33 => format!("subvolume {}", u64_at(item, 25)),
                    184 => "shared".to_string(),
                    _ => "other".to_string(),
                };
                *by_root.entry(who).or_default() += bytes;
                Ok(())
            });
        }
        let mib = |b: u64| b as f64 / (1u64 << 20) as f64;
        let mut out = format!(
            "changed: {blocks} blocks of 64 KiB ({:.0} MiB), {tree_only} with nodes only, {data_only} with data only",
            mib(blocks * BLOCK)
        );
        let mut t: Vec<_> = trees.into_iter().collect();
        t.sort_by_key(|x| std::cmp::Reverse(x.1));
        out += &format!(
            "\n  nodes by tree: {}",
            t.iter().take(8).map(|(o, b)| format!("{o}: {:.1} MiB", mib(*b))).collect::<Vec<_>>().join(", ")
        );
        let mut d: Vec<_> = by_root.into_iter().collect();
        d.sort_by_key(|x| std::cmp::Reverse(x.1));
        out += &format!(
            "\n  data by owner: {}",
            d.iter().take(8).map(|(o, b)| format!("{o}: {:.1} MiB", mib(*b))).collect::<Vec<_>>().join(", ")
        );
        out
    }

    pub fn used(&self, block: usize) -> bool {
        self.table.get(block).is_some_and(|&v| v != 0)
    }

    /// Whether the block must be resent relative to `prev`.
    pub fn changed(&self, prev: &Digests, block: usize) -> bool {
        let cur = self.table.get(block).copied().unwrap_or(0);
        cur == ALWAYS || prev.table.get(block).copied().unwrap_or(0) != cur
    }

    /// Saves the table together with the data that ties it to a server version and a volume.
    pub fn save(&self, path: &Path, meta: &CbtMeta) -> std::io::Result<()> {
        let raw: Vec<u8> = self.table.iter().flat_map(|v| v.to_le_bytes()).collect();
        let packed = lz4_flex::block::compress_prepend_size(&raw);
        let tmp = path.with_extension("tmp");
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(MAGIC2)?;
        for v in [meta.version_id, meta.generation, meta.partition_offset, meta.table_len()] {
            f.write_all(&v.to_le_bytes())?;
        }
        f.write_all(&(meta.owner.len() as u32).to_le_bytes())?;
        f.write_all(meta.owner.as_bytes())?;
        f.write_all(&packed)?;
        f.sync_all()?;
        std::fs::rename(tmp, path)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Reads a table saved by `save`. Tables of format 1 have no owner (empty).
    pub fn load(path: &Path) -> std::io::Result<(Digests, CbtMeta)> {
        let mut f = std::fs::File::open(path)?;
        let mut all = Vec::new();
        f.read_to_end(&mut all)?;
        let invalid = || std::io::Error::other("invalid CBT file");
        if all.len() < 40 || (&all[..8] != MAGIC && &all[..8] != MAGIC2) {
            return Err(invalid());
        }
        let (owner, data) = if &all[..8] == MAGIC2 {
            let n = all.get(40..44).ok_or_else(invalid)?;
            let n = u32::from_le_bytes(n.try_into().unwrap()) as usize;
            let owner = all.get(44..44 + n).ok_or_else(invalid)?;
            (String::from_utf8(owner.to_vec()).map_err(|_| invalid())?, 44 + n)
        } else {
            (String::new(), 40)
        };
        let meta = CbtMeta {
            version_id: u64_at(&all, 8),
            generation: u64_at(&all, 16),
            partition_offset: u64_at(&all, 24),
            len: u64_at(&all, 32),
            owner,
        };
        let raw = lz4_flex::block::decompress_size_prepended(&all[data..]).map_err(std::io::Error::other)?;
        let table: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        if table.len() as u64 != meta.len {
            return Err(std::io::Error::other("truncated CBT file"));
        }
        Ok((Digests { table, covered: Vec::new(), sector: 0, csum_type: CsumType::Crc32c }, meta))
    }
}

#[derive(Clone, Debug)]
pub struct CbtMeta {
    /// Server version the table corresponds to.
    pub version_id: u64,
    pub generation: u64,
    pub partition_offset: u64,
    len: u64,
    /// What the table belongs to (the caller's identity of server, task, image and volume);
    /// empty in tables of format 1.
    pub owner: String,
}

impl CbtMeta {
    pub fn new(version_id: u64, generation: u64, partition_offset: u64, d: &Digests) -> CbtMeta {
        CbtMeta { version_id, generation, partition_offset, len: d.table.len() as u64, owner: String::new() }
    }

    pub fn owned(self, owner: &str) -> CbtMeta {
        CbtMeta { owner: owner.to_string(), ..self }
    }

    fn table_len(&self) -> u64 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usedmap::{Range, Stats};

    #[test]
    fn table_keeps_its_owner_and_reads_format_1() {
        let dir = std::env::temp_dir().join(format!("abb-cbt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = Digests::from_table(vec![0, 7, 9]);
        let path = dir.join("a.cbt");
        d.save(&path, &CbtMeta::new(12, 34, 1 << 20, &d).owned("server task sda 2 uuid")).unwrap();
        let (t, meta) = Digests::load(&path).unwrap();
        assert_eq!(t.table, vec![0, 7, 9]);
        assert_eq!((meta.version_id, meta.generation, meta.partition_offset), (12, 34, 1 << 20));
        assert_eq!(meta.owner, "server task sda 2 uuid");

        // Format 1: same header, no owner.
        let mut old = MAGIC.to_vec();
        for v in [5u64, 6, 7, 3] {
            old.extend(v.to_le_bytes());
        }
        old.extend(lz4_flex::block::compress_prepend_size(&[0u64, 7, 9].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()));
        std::fs::write(&path, old).unwrap();
        let (t, meta) = Digests::load(&path).unwrap();
        assert_eq!((t.table, meta.version_id, meta.owner.as_str()), (vec![0, 7, 9], 5, ""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn straddling_node_counts_in_both_blocks() {
        let crc = CsumType::Crc32c;
        let node = Range { physical: BLOCK - 4096, len: 16384, kind: Kind::Tree, logical: 1 << 30, generation: 7, salt: 0 };
        assert!(tree_part(&node, 0, crc).is_some());
        assert!(tree_part(&node, 1, crc).is_some());
        assert!(tree_part(&node, 2, crc).is_none());
        let aligned = Range { physical: 2 * BLOCK, ..node };
        assert_eq!((tree_part(&aligned, 1, crc), tree_part(&aligned, 3, crc)), (None, None));
        assert!(tree_part(&aligned, 2, crc).is_some());

        // verify_block of the second block expects the node's contribution, as computed.
        let map = UsedMap { excluded_data: Vec::new(), ranges: vec![node], stats: Stats::default() };
        let table = vec![tree_part(&node, 0, crc).unwrap(), tree_part(&node, 1, crc).unwrap(), 0];
        let d = Digests { table, covered: vec![0; 8], sector: 4096, csum_type: crc };
        let data = vec![0u8; BLOCK as usize];
        assert!(d.verify_block(&map, 1, &data).is_ok());
        assert!(d.verify_block(&map, 0, &data).is_ok());
        // Same node, another generation: the second block changes too.
        let moved = Range { generation: 8, ..node };
        assert_ne!(tree_part(&moved, 1, crc), tree_part(&node, 1, crc));
    }

    #[test]
    fn checksum_values() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..10000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut c = [0u8; 32];
            c[..8].copy_from_slice(&x.to_le_bytes());
            c[8..16].copy_from_slice(&(!x).to_le_bytes());
            // crc32c as it always counted; wider checksums never with the UNCOVERED bit.
            assert_eq!(csum_value(&c[..4]), x as u32 as u64);
            assert_eq!(csum_value(&c[..8]), x & !UNCOVERED);
            assert_eq!(csum_value(&c), x & !UNCOVERED);
        }
        // In the log: crc32c and xxhash64 as numbers, sha256 and blake2b as their bytes.
        assert_eq!(hex(CsumType::Crc32c, &CsumType::Crc32c.compute(b"123456789")[..4]), "e3069283");
        assert_eq!(hex(CsumType::Xxhash64, &CsumType::Xxhash64.compute(b"abc")[..8]), "44bc2cf5ad770999");
        let sha = hex(CsumType::Sha256, &CsumType::Sha256.compute(b"abc"));
        assert_eq!(sha, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let b2 = hex(CsumType::Blake2b, &CsumType::Blake2b.compute(b"abc"));
        assert_eq!(b2, "bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319");
    }

    #[test]
    fn data_sectors_by_checksum_type() {
        // One block of data: its first sector has a checksum, the others none (NOCOW, prealloc).
        let data: Vec<u8> = (0..BLOCK as usize).map(|i| (i * 7 % 251) as u8).collect();
        let r = Range { physical: 0, len: BLOCK, kind: Kind::Data, logical: 1 << 30, generation: 7, salt: 0 };
        let map = UsedMap { excluded_data: Vec::new(), ranges: vec![r], stats: Stats::default() };
        for t in [CsumType::Crc32c, CsumType::Xxhash64, CsumType::Sha256, CsumType::Blake2b] {
            // Sectors without checksums count by their crc32c whatever the filesystem's checksum.
            let expected = data.chunks(4096).enumerate().fold(0u64, |sum, (i, s)| {
                let v = if i == 0 { csum_value(&t.compute(s)[..t.size()]) } else { crc32c::crc32c(s) as u64 | UNCOVERED };
                sum.wrapping_add(mix((i as u64 * 4096) ^ mix(v)))
            });
            let d = Digests { table: vec![expected], covered: vec![1], sector: 4096, csum_type: t };
            assert!(d.verify_block(&map, 0, &data).is_ok(), "{}", t.name());
        }
    }

    #[test]
    fn tree_parts_by_checksum_type() {
        let r = Range { physical: 3 * BLOCK, len: 16384, kind: Kind::Tree, logical: 5 << 30, generation: 42, salt: 0x1234_5678_9abc_def1 };
        // crc32c: the contribution as it always was, so saved tables stay valid.
        let before = mix(r.physical ^ mix(r.logical ^ mix(r.generation ^ r.salt)));
        assert_eq!(tree_part(&r, 3, CsumType::Crc32c), Some(before));
        let xx = tree_part(&r, 3, CsumType::Xxhash64).unwrap();
        let sha = tree_part(&r, 3, CsumType::Sha256).unwrap();
        let b2 = tree_part(&r, 3, CsumType::Blake2b).unwrap();
        // A change between any two types (btrfstune --csum) changes the contribution.
        assert!(xx != before && sha != before && b2 != before && xx != sha && xx != b2 && sha != b2);
    }

    /// A btrfs of checksum type `csum` with files, from mkfs.btrfs --rootdir (None without it).
    fn mkfs_with_files(name: &str, csum: &str) -> Option<std::path::PathBuf> {
        let root = std::env::temp_dir().join(format!("btrfs-image-test-{}-{name}", std::process::id())).join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for i in 0..8 {
            let data: Vec<u8> = (0..(i + 1) * 40000)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            std::fs::write(root.join(format!("f{i}")), data).unwrap();
        }
        crate::tests::mkfs(name, &["--csum", csum, "--rootdir", root.to_str().unwrap()])
    }

    /// Every used block of the btrfs in `img` passes `verify_block` as read for sending; then a
    /// byte changed in the first data sector with a checksum (`covered`), or without one, must
    /// fail it. Returns the log of that failure.
    fn verify_then_corrupt(img: &std::path::Path, t: CsumType, covered: bool) -> String {
        use crate::image::fill_window;
        let fs = Filesystem::open(img).unwrap();
        let map = UsedMap::build(&fs).unwrap();
        let cap = Capture::default();
        let d = Digests::compute(&fs, &cap, &map).unwrap();
        assert_eq!(d.csum_type, t);
        let mut corrupt: Option<(usize, Vec<u8>, usize)> = None;
        for b in (0..d.table.len()).filter(|&b| d.used(b)) {
            let start = b as u64 * BLOCK;
            let mut buf = vec![0u8; (fs.sb.total_bytes - start).min(BLOCK) as usize];
            fs.read_at(&mut buf, start).unwrap();
            assert!(fill_window(&fs, &cap, &map, start, &mut buf).unwrap());
            d.verify_block(&map, b, &buf).unwrap();
            let sector = map.ranges.iter().filter(|r| r.kind == Kind::Data).find_map(|r| {
                (r.physical.max(start)..(r.physical + r.len).min(start + BLOCK))
                    .step_by(d.sector as usize)
                    .find(|&p| d.is_covered(p / d.sector) == covered)
            });
            if let (None, Some(p)) = (corrupt.as_ref(), sector) {
                corrupt = Some((b, buf, (p - start) as usize));
            }
        }
        let (b, mut buf, o) = corrupt.unwrap_or_else(|| panic!("{}: no data sector with covered = {covered}", t.name()));
        buf[o + 100] ^= 1;
        assert!(matches!(d.verify_block(&map, b, &buf), Err(Error::Format(_))), "{}", t.name());
        d.explain_block(&fs, &cap, &map, b, &buf)
    }

    /// Cuts the first checksum item of the btrfs in `img` to `keep(its length)` bytes, on every
    /// copy of its node.
    fn cut_first_csum_item(img: &std::path::Path, keep: impl Fn(usize) -> usize) {
        use std::os::unix::fs::FileExt;
        let fs = Filesystem::open(img).unwrap();
        let (root, _) = fs.tree_root(CSUM_TREE_OBJECTID).unwrap();
        let mut ed = crate::edit::Editor::new(&fs);
        let (key, item) = ed.find_first(root, EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY).unwrap().unwrap();
        ed.replace(root, key, &item[..keep(item.len())]).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
        for (logical, node) in ed.finish() {
            for phys in fs.physical(logical).unwrap() {
                f.write_all_at(&node, phys).unwrap();
            }
        }
    }

    #[test]
    fn data_verified_with_each_checksum_type() {
        for (csum, t) in crate::tests::CSUMS {
            let Some(img) = mkfs_with_files(&format!("cbt-{csum}"), csum) else { return };
            let why = verify_then_corrupt(&img, t, true);
            // Only the changed sector, with the checksums of the filesystem's type.
            assert_eq!(why.matches("MISMATCH").count(), 1, "{csum}: {why}");
            assert!(why.contains("csum ok") && why.contains(t.name()), "{csum}: {why}");
            let _ = std::fs::remove_dir_all(img.parent().unwrap());
        }
    }

    #[test]
    fn data_without_checksums_verified_with_each_checksum_type() {
        for (csum, t) in crate::tests::CSUMS {
            let Some(img) = mkfs_with_files(&format!("cbt-nocsum-{csum}"), csum) else { return };
            // Half of the sectors of the first item lose their checksums, as NOCOW data has none.
            cut_first_csum_item(&img, |len| len / t.size() / 2 * t.size());
            let why = verify_then_corrupt(&img, t, false);
            assert!(why.contains("no csum") && !why.contains("MISMATCH"), "{csum}: {why}");
            let _ = std::fs::remove_dir_all(img.parent().unwrap());
        }
    }

    #[test]
    fn csum_item_of_a_wrong_size_refused() {
        for (csum, _) in crate::tests::CSUMS {
            let Some(img) = mkfs_with_files(&format!("cbt-item-{csum}"), csum) else { return };
            // One byte short: never a multiple of 4, 8 or 32.
            cut_first_csum_item(&img, |len| len - 1);
            let fs = Filesystem::open(&img).unwrap();
            let map = UsedMap::build(&fs).unwrap();
            let r = Digests::compute(&fs, &Capture::default(), &map);
            assert!(matches!(r, Err(Error::Format(e)) if e.starts_with("csum item at")), "{csum}");
            let _ = std::fs::remove_dir_all(img.parent().unwrap());
        }
    }
}
