//! Block stream to the server (`backup/upload_block`): piece planning, parallel preparation
//! (read, reassembly, verification, LZ4) and in-order sending.

use crate::backup::{Interval, Job, LOG_VOLUME_DONE, LOG_VOLUME_START, Source, alias};
use crate::disk::Disk;
use crate::raw;
use crate::volume::Vol;
use abb_proto::transport::{Error, Result};
use abb_proto::{Connection, Value, request};
use btrfs_image::cbt::{self, Digests};
use btrfs_image::device::Device;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MIB: u64 = 1 << 20;
/// Maximum length of an "unused" message (the official agent sends up to ~2 GiB).
const MAX_UNUSED_RUN: u64 = 1 << 30;

/// A piece of the stream, in the order it must be sent.
pub enum Piece {
    /// Disk bytes in `[start, end)` to read, reassemble, verify and send. With `check` the
    /// piece is sent only if the digest computed while reading it differs from the previous
    /// backup's; otherwise it goes as "used, unchanged".
    Data { start: u64, end: u64, cbt: bool, check: Option<Check> },
    /// Piece without data.
    Run(Run),
    /// `log_report` entry for a volume (start or end).
    Log(u64, String),
}

/// How a piece read in full is compared with the previous backup.
#[derive(Clone, Copy)]
pub enum Check {
    /// Block of an ext volume (volume, block).
    Vol(usize, usize),
    /// Area outside the volumes (EFI system partition, partition tables, free space): digest of
    /// the piece, by disk offset, in [`RawTables`].
    Raw,
}

/// Digests of the areas outside the volumes, by disk and offset: those of the previous backup
/// and those computed by this one.
#[derive(Default)]
pub struct RawTables {
    pub prev: Vec<std::collections::HashMap<u64, u64>>,
    pub cur: Mutex<Vec<std::collections::HashMap<u64, u64>>>,
    /// Server and task the digests belong to: version ids of another server or task say
    /// nothing about the base.
    owner: String,
}

impl RawTables {
    fn path(d: &Disk) -> std::path::PathBuf {
        std::path::Path::new(crate::state::STATE_DIR).join("cbt").join(format!("{}.raw", d.image_name()))
    }

    /// The previous backup's digests, if they belong to `base_version_id` of `owner`.
    pub fn load(disks: &[(Disk, Vec<Interval>)], base_version_id: u64, owner: &str) -> RawTables {
        let prev = disks
            .iter()
            .map(|(d, _)| {
                let j: Option<serde_json::Value> = std::fs::read(Self::path(d)).ok().and_then(|b| serde_json::from_slice(&b).ok());
                match j {
                    Some(j) if j["version_id"].as_u64() == Some(base_version_id) && j["owner"].as_str() == Some(owner) => j["blocks"]
                        .as_object()
                        .map(|m| m.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.as_u64()?))).collect())
                        .unwrap_or_default(),
                    _ => Default::default(),
                }
            })
            .collect();
        RawTables { prev, cur: Mutex::new(vec![Default::default(); disks.len()]), owner: owner.to_string() }
    }

    /// Saves this backup's digests as the base for the next one.
    pub fn save(&self, disks: &[(Disk, Vec<Interval>)], version_id: u64) {
        // The directory is otherwise created only when the volume tables are written, which
        // happens after this call: the first backup of a disk would fail here with ENOENT.
        let dir = std::path::Path::new(crate::state::STATE_DIR).join("cbt");
        let _ = std::fs::create_dir_all(dir);
        let cur = self.cur.lock().unwrap();
        for ((d, _), blocks) in disks.iter().zip(cur.iter()) {
            let m: serde_json::Map<String, serde_json::Value> = blocks.iter().map(|(k, v)| (k.to_string(), (*v).into())).collect();
            let j = serde_json::json!({ "version_id": version_id, "owner": self.owner, "blocks": m });
            if let Err(e) = crate::state::write_atomic(&Self::path(d), j.to_string().as_bytes(), 0o644) {
                eprintln!("saving the digests of {}: {e}", d.name);
            }
        }
    }
}

/// Before an incremental: reads and digests the areas outside the volumes, and turns the
/// pieces unchanged since the previous backup into "used, unchanged" ones, so that the total
/// announced to the server (the console's progress bar) counts only what is sent. A whole
/// partition copied raw takes minutes: `stop` ends it early.
pub fn settle_raw(plans: &mut [Vec<Piece>], disks: &[(Disk, Vec<Interval>)], raws: &RawTables, stop: impl Fn() -> bool) -> Result<()> {
    settle_from(plans, &open_devices(disks)?, raws, stop)
}

fn settle_from(plans: &mut [Vec<Piece>], devs: &[Device], raws: &RawTables, stop: impl Fn() -> bool) -> Result<()> {
    let jobs: Vec<(usize, usize, u64, u64)> = plans
        .iter()
        .enumerate()
        .flat_map(|(n, plan)| {
            // What the base does not have is read once, when it is sent.
            plan.iter().enumerate().filter_map(move |(k, p)| match *p {
                Piece::Data { start, end, check: Some(Check::Raw), .. } if raws.prev[n].contains_key(&start) => Some((n, k, start, end)),
                _ => None,
            })
        })
        .collect();
    parallel_ordered(
        jobs.len(),
        |i| {
            let (n, _, start, end) = jobs[i];
            let mut buf = vec![0u8; (end - start) as usize];
            devs[n].read_exact_at(&mut buf, start)?;
            Ok(xxhash_rust::xxh3::xxh3_64(&buf).max(1))
        },
        |next| {
            for &(n, k, start, end) in &jobs {
                if stop() {
                    return Err(Error::Protocol("backup cancelled".into()));
                }
                let h = next()?;
                if raws.prev[n].get(&start) == Some(&h) {
                    raws.cur.lock().unwrap()[n].insert(start, h);
                    plans[n][k] = Piece::Run(Run { start, end, used: true, changed: false, cbt: true });
                }
            }
            Ok(())
        },
    )
}

/// Message without data (possibly extended over contiguous pieces with the same flags).
#[derive(Clone, Copy)]
pub struct Run {
    start: u64,
    end: u64,
    used: bool,
    changed: bool,
    cbt: bool,
}

/// Plan for a full backup: 1 MiB windows; those with no used bytes become "unused"
/// messages.
pub fn plan_full(d: &Disk, intervals: &[Interval], volumes: &[Vol]) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut announced = vec![false; intervals.len()];
    let mut w = 0;
    while w < d.size {
        let we = (w + MIB).min(d.size);
        let mut used = false;
        let mut done = Vec::new();
        for (k, i) in intervals.iter().enumerate() {
            if i.start >= we || i.end <= w {
                continue;
            }
            if let (Some(p), true) = (&i.part, i.kind == 1 || i.kind == 2) {
                if !announced[k] {
                    announced[k] = true;
                    out.push(Piece::Log(LOG_VOLUME_START, raw::log_name(i, p)));
                }
                if we >= i.end {
                    done.push(raw::log_name(i, p));
                }
            }
            used |= match i.source {
                Source::Raw => true,
                Source::Excluded(_) => false,
                Source::Vol(v) => {
                    let off = i.part.as_ref().unwrap().offset;
                    volumes[v].any_used(w.max(i.start) - off, we.min(i.end) - off)
                }
            };
        }
        let raw = intervals.iter().filter(|i| i.start < we && i.end > w).all(|i| matches!(i.source, Source::Raw));
        out.push(if used {
            Piece::Data { start: w, end: we, cbt: false, check: raw.then_some(Check::Raw) }
        } else {
            Piece::Run(Run { start: w, end: we, used: false, changed: true, cbt: false })
        });
        out.extend(done.into_iter().map(|a| Piece::Log(LOG_VOLUME_DONE, a)));
        w = we;
    }
    out
}

/// Plan for an incremental: 64 KiB blocks with `is_interval_cbt:1` inside volumes; the rest
/// of the disk (GPT tables, ESP, ...) is sent again in full, as the official agent does, and so
/// are volumes with no CBT table of the base (`None` in `prev`: a new disk or volume).
pub fn plan_incremental(intervals: &[Interval], volumes: &[Vol], prev: &[Option<Digests>]) -> Vec<Piece> {
    let mut out = Vec::new();
    for i in intervals {
        let logged = i.part.as_ref().filter(|_| i.kind == 1 || i.kind == 2).map(|p| raw::log_name(i, p));
        if let Some(a) = &logged {
            out.push(Piece::Log(LOG_VOLUME_START, a.clone()));
        }
        match i.source {
            Source::Excluded(_) => {
                // "Changed": whatever the base had there (a volume excluded since) is dropped.
                out.push(Piece::Run(Run { start: i.start, end: i.end, used: false, changed: true, cbt: false }));
            }
            Source::Raw => {
                let mut w = i.start;
                while w < i.end {
                    let we = ((w / MIB + 1) * MIB).min(i.end);
                    out.push(Piece::Data { start: w, end: we, cbt: false, check: Some(Check::Raw) });
                    w = we;
                }
            }
            Source::Vol(v) if prev[v].is_none() => {
                // As in a full backup: used MiBs sent, free ones described as unused.
                let off = i.part.as_ref().unwrap().offset;
                let mut w = i.start;
                while w < i.end {
                    let we = ((w / MIB + 1) * MIB).min(i.end);
                    out.push(if volumes[v].any_used(w - off, we - off) {
                        Piece::Data { start: w, end: we, cbt: false, check: None }
                    } else {
                        Piece::Run(Run { start: w, end: we, used: false, changed: true, cbt: false })
                    });
                    w = we;
                }
            }
            Source::Vol(v) => {
                let (vol, old) = (&volumes[v], prev[v].as_ref().unwrap());
                let blocks = (i.end - i.start).div_ceil(cbt::BLOCK);
                let per_mib = MIB / cbt::BLOCK;
                let btrfs = vol.changed(old, 0).is_some();
                let (mut whole, mut freed) = (false, false);
                for k in 0..blocks {
                    let s = i.start + k * cbt::BLOCK;
                    let e = (s + cbt::BLOCK).min(i.end);
                    // A MiB holding data is described as a whole, as by a full backup: what did
                    // not change in it goes as "used, unchanged", without splitting it at every
                    // free 64 KiB block (hundreds of thousands of messages on a big fragmented
                    // btrfs). Freed blocks keep their old content, which nothing reads.
                    if k % per_mib == 0 {
                        let mib = k..(k + per_mib).min(blocks);
                        whole = btrfs && mib.clone().any(|b| vol.block_used(b as usize));
                        // A free MiB gets one "changed" flag (data there before), so that free
                        // MiBs in a row make a single message.
                        freed = btrfs && mib.clone().any(|b| old.used(b as usize));
                    }
                    let k = k as usize;
                    if whole && !(vol.block_used(k) && vol.changed(old, k) == Some(true)) {
                        out.push(Piece::Run(Run { start: s, end: e, used: true, changed: false, cbt: true }));
                        continue;
                    }
                    out.push(if !vol.block_used(k) {
                        Piece::Run(Run { start: s, end: e, used: false, changed: if btrfs { freed } else { old.used(k) }, cbt: true })
                    } else {
                        match vol.changed(old, k) {
                            Some(false) => Piece::Run(Run { start: s, end: e, used: true, changed: false, cbt: true }),
                            Some(true) => Piece::Data { start: s, end: e, cbt: true, check: None },
                            None if vol.skip_block(old, k) => Piece::Run(Run { start: s, end: e, used: true, changed: false, cbt: true }),
                            None => Piece::Data { start: s, end: e, cbt: true, check: Some(Check::Vol(v, k)) },
                        }
                    });
                }
            }
        }
        if let Some(a) = logged {
            out.push(Piece::Log(LOG_VOLUME_DONE, a));
        }
    }
    align(merge_changed(out))
}

const ALIGN: u64 = 4096;

/// Pieces on the 4096-byte grid, as the official agent sends them (`setAlignment(4096)`): where
/// two pieces meet off the grid (a partition ending at a sector that is not a multiple of 8,
/// such as the last one before the backup GPT), the 4096 bytes around the boundary become a
/// data piece of their own, read and sent whatever the sources on either side (excluded areas
/// read as zeros), and the pieces next to it are shortened.
fn align(pieces: Vec<Piece>) -> Vec<Piece> {
    let range = |p: &Piece| match *p {
        Piece::Data { start, end, .. } | Piece::Run(Run { start, end, .. }) => Some((start, end)),
        Piece::Log(..) => None,
    };
    let ranges: Vec<(u64, u64)> = pieces.iter().filter_map(range).collect();
    // Grid cells holding a boundary off the grid, joined when they touch.
    let mut cells: Vec<(u64, u64)> = Vec::new();
    for w in ranges.windows(2) {
        let b = w[1].0;
        if b % ALIGN == 0 || w[0].1 != b {
            continue;
        }
        let cell = (b - b % ALIGN, (b - b % ALIGN + ALIGN).min(ranges.last().unwrap().1));
        match cells.last_mut() {
            Some(last) if last.1 >= cell.0 => last.1 = last.1.max(cell.1),
            _ => cells.push(cell),
        }
    }
    if cells.is_empty() {
        return pieces;
    }
    let mut out = Vec::with_capacity(pieces.len() + 2 * cells.len());
    let mut next = 0;
    for p in pieces {
        let Some((s, e)) = range(&p) else {
            out.push(p);
            continue;
        };
        // What is left of the piece outside the cells, after the cells before it.
        let (mut ns, mut ne) = (s, e);
        for &(cs, ce) in cells[next..].iter().take_while(|c| c.0 < e) {
            if cs <= ns {
                ns = ns.max(ce);
            } else {
                ne = ne.min(cs);
            }
        }
        if ns >= ne {
            continue;
        }
        while next < cells.len() && cells[next].1 <= ns {
            out.push(Piece::Data { start: cells[next].0, end: cells[next].1, cbt: false, check: None });
            next += 1;
        }
        out.push(match p {
            Piece::Data { cbt, check, .. } => Piece::Data { start: ns, end: ne, cbt, check },
            Piece::Run(r) => Piece::Run(Run { start: ns, end: ne, ..r }),
            Piece::Log(..) => unreachable!(),
        });
    }
    out.extend(cells[next..].iter().map(|&(start, end)| Piece::Data { start, end, cbt: false, check: None }));
    out
}

/// Joins consecutive changed 64 KiB blocks into pieces of up to 1 MiB (never across a MiB
/// boundary): fewer messages for the server. Unchanged blocks are never sent again: an
/// incremental costs the server mostly the bytes it writes (joining across them tripled the
/// data for the same time).
fn merge_changed(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
    for p in pieces {
        if let Piece::Data { start, end, cbt: true, check: None } = p
            && let Some(Piece::Data { start: ps, end: pe, cbt: true, check: None }) = out.last_mut()
            && *pe == start
            && *ps / MIB == (end - 1) / MIB
        {
            *pe = end;
            continue;
        }
        out.push(p);
    }
    out
}

/// Disk bytes in `[start, end)` as they go into the image: read from the device, reassembled
/// and verified for volumes, zeroed for excluded areas.
fn build(dev: &Device, intervals: &[Interval], volumes: &[Vol], start: u64, end: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; (end - start) as usize];
    dev.read_exact_at(&mut buf, start)?;
    for i in intervals.iter().filter(|i| i.start < end && i.end > start) {
        let (s, e) = (start.max(i.start), end.min(i.end));
        let seg = &mut buf[(s - start) as usize..(e - start) as usize];
        match i.source {
            Source::Raw => {}
            Source::Excluded(_) => seg.fill(0),
            Source::Vol(v) => {
                let p = i.part.as_ref().unwrap();
                volumes[v].fill(s - p.offset, seg).map_err(|e| Error::Protocol(format!("volume {}: {e}", alias(p))))?;
            }
        }
    }
    Ok(buf)
}

/// A ready data piece: compressed, with its read time. Empty `packed` = unchanged.
pub struct Ready {
    packed: Vec<u8>,
    len: u64,
    unchanged: bool,
    read_time: Duration,
}

struct Queue<T> {
    done: BTreeMap<usize, Result<T>>,
    /// First result not yet delivered.
    consumed: usize,
    abort: bool,
}

/// Preparation threads: `performance.workers` from the configuration, or one per CPU (at most
/// 8). `ABB_WORKERS` overrides it (for measurements).
pub fn workers() -> usize {
    if let Some(n) = std::env::var("ABB_WORKERS").ok().and_then(|v| v.parse::<usize>().ok()) {
        return n.max(1);
    }
    match crate::config::get().performance.workers {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8),
        n => n,
    }
}

/// Computes `produce(0..count)` on multiple threads and passes `consume` a function that
/// returns the results in order. Workers stay at most a few pieces ahead of the consumer.
fn parallel_ordered<T: Send, R>(
    count: usize,
    produce: impl Fn(usize) -> Result<T> + Sync,
    consume: impl FnOnce(&mut dyn FnMut() -> Result<T>) -> Result<R>,
) -> Result<R> {
    let nworkers = workers();
    let lookahead = 4 * nworkers;
    let next = AtomicUsize::new(0);
    let queue = Mutex::new(Queue { done: BTreeMap::new(), consumed: 0, abort: false });
    let cv = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..nworkers {
            scope.spawn(|| {
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= count {
                        return;
                    }
                    {
                        let mut q = queue.lock().unwrap();
                        while !q.abort && idx >= q.consumed + lookahead {
                            q = cv.wait(q).unwrap();
                        }
                        if q.abort {
                            return;
                        }
                    }
                    // A panic would leave the consumer waiting forever: it becomes an error.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| produce(idx)))
                        .unwrap_or_else(|_| Err(Error::Protocol(format!("internal error preparing piece {idx}"))));
                    let mut q = queue.lock().unwrap();
                    q.done.insert(idx, r);
                    cv.notify_all();
                }
            });
        }
        let mut idx = 0;
        let mut next_result = || -> Result<T> {
            let mut q = queue.lock().unwrap();
            loop {
                if let Some(r) = q.done.remove(&idx) {
                    idx += 1;
                    q.consumed = idx;
                    cv.notify_all();
                    return r;
                }
                if idx >= count {
                    return Err(Error::Protocol("no more results".into()));
                }
                q = cv.wait(q).unwrap();
            }
        };
        let result = consume(&mut next_result);
        let mut q = queue.lock().unwrap();
        q.abort = true;
        cv.notify_all();
        result
    })
}

/// Data jobs of the plan: (disk, start, end, check).
pub(crate) type DataJob = (usize, u64, u64, Option<Check>);

fn data_jobs(plans: &[Vec<Piece>]) -> Vec<DataJob> {
    plans
        .iter()
        .enumerate()
        .flat_map(|(n, plan)| {
            plan.iter().filter_map(move |p| match p {
                Piece::Data { start, end, check, .. } => Some((n, *start, *end, *check)),
                _ => None,
            })
        })
        .collect()
}

fn produce(
    devs: &[Device],
    disks: &[(Disk, Vec<Interval>)],
    volumes: &[Vol],
    prev: Option<&[Option<Digests>]>,
    raws: &RawTables,
    compress: bool,
    (n, start, end, check): DataJob,
) -> Result<Ready> {
    let t = Instant::now();
    let raw = build(&devs[n], &disks[n].1, volumes, start, end)?;
    let unchanged = match (check, prev) {
        (Some(Check::Vol(v, k)), Some(prev)) => prev[v].as_ref().is_some_and(|old| volumes[v].unchanged(old, k)),
        (Some(Check::Raw), _) => {
            let h = xxhash_rust::xxh3::xxh3_64(&raw).max(1);
            raws.cur.lock().unwrap()[n].insert(start, h);
            prev.is_some() && raws.prev[n].get(&start) == Some(&h)
        }
        _ => false,
    };
    let len = raw.len() as u64;
    let packed = match (unchanged, compress) {
        (true, _) => Vec::new(),
        (false, true) => lz4_flex::block::compress(&raw),
        (false, false) => raw,
    };
    Ok(Ready { packed, len, unchanged, read_time: t.elapsed() })
}

/// For each volume, the index of the last data job that reads from it (`None`: none does).
pub(crate) fn last_reads(disks: &[(Disk, Vec<Interval>)], jobs: &[DataJob], nvolumes: usize) -> Vec<Option<usize>> {
    let mut last = vec![None; nvolumes];
    for (k, &(n, start, end, _)) in jobs.iter().enumerate() {
        for i in disks[n].1.iter().filter(|i| i.start < end && i.end > start) {
            if let Source::Vol(v) = i.source {
                last[v] = Some(k);
            }
        }
    }
    last
}

fn open_devices(disks: &[(Disk, Vec<Interval>)]) -> Result<Vec<Device>> {
    Ok(disks.iter().map(|(d, _)| Device::open(&d.device())).collect::<std::io::Result<_>>()?)
}

/// Sends the plan's block stream.
#[allow(clippy::too_many_arguments)]
pub fn upload(
    job: &Job,
    logc: &mut Connection,
    disks: &[(Disk, Vec<Interval>)],
    plans: &[Vec<Piece>],
    volumes: &[Vol],
    prev: Option<&[Option<Digests>]>,
    snapshot_time: Duration,
    (compress, encrypt): (bool, bool),
    raws: &RawTables,
) -> Result<()> {
    let sess = job.sess;
    let devs = open_devices(disks)?;
    let jobs = data_jobs(plans);
    let mut up = if encrypt { sess.connect()? } else { sess.connect_plain()? };
    let open = up.call(&request(
        "backup",
        vec![
            ("subaction", Value::str("upload_block")),
            ("is_cache", Value::Int(0)),
            ("running_task_id", Value::Int(job.rt.running_task_id)),
            ("token", Value::str(crate::session::token(&sess.state))),
        ],
    ))?;
    if open.get("success").and_then(Value::as_int) != Some(1) {
        return Err(Error::Protocol(format!("upload_block rejected: {open:?}")));
    }
    // Results come in order: once job k is delivered, every job up to k has been read.
    let last = last_reads(disks, &jobs, volumes.len());
    let read = |k: Option<usize>| {
        for (v, l) in last.iter().enumerate() {
            if l.is_none() || k.is_none() || *l == k {
                volumes[v].release();
            }
        }
    };
    parallel_ordered(
        jobs.len(),
        |i| produce(&devs, disks, volumes, prev, raws, compress, jobs[i]),
        |next| send_stream(job, logc, &mut up, disks, plans, snapshot_time, compress, next, &read),
    )
}

/// Offline test: everything a full backup would send, read, reassembled, verified and
/// compressed. Returns (bytes read, compressed bytes).
/// With `image`, the data of each disk is also written to `<image>.<disk>.img` (sparse), as the
/// server would store it.
pub fn bench(disks: &[(Disk, Vec<Interval>)], volumes: &[Vol], limit: Option<u64>, image: Option<&str>) -> Result<(u64, u64)> {
    let plans: Vec<Vec<Piece>> = disks.iter().map(|(d, iv)| plan_full(d, iv, volumes)).collect();
    let devs = open_devices(disks)?;
    let mut jobs = data_jobs(&plans);
    if let Some(limit) = limit {
        let mut total = 0;
        jobs.retain(|j| {
            total += j.2 - j.1;
            total <= limit
        });
    }
    let files: Vec<Option<std::fs::File>> = disks
        .iter()
        .map(|(d, _)| {
            image
                .map(|i| {
                    let f = std::fs::File::create(format!("{i}.{}.img", d.name))?;
                    f.set_len(d.size)?;
                    Ok::<_, std::io::Error>(f)
                })
                .transpose()
        })
        .collect::<std::io::Result<_>>()?;
    let raws = RawTables { prev: vec![Default::default(); disks.len()], cur: Mutex::new(vec![Default::default(); disks.len()]), owner: String::new() };
    let t = Instant::now();
    parallel_ordered(
        jobs.len(),
        |i| produce(&devs, disks, volumes, None, &raws, true, jobs[i]),
        |next| {
            let (mut raw, mut packed) = (0u64, 0u64);
            for k in 0..jobs.len() {
                let r = next()?;
                if let Some(f) = &files[jobs[k].0] {
                    let data = lz4_flex::block::decompress(&r.packed, r.len as usize)
                        .map_err(|e| Error::Protocol(format!("lz4: {e}")))?;
                    std::os::unix::fs::FileExt::write_all_at(f, &data, jobs[k].1)?;
                }
                raw += r.len;
                packed += r.packed.len() as u64;
                if k % 4096 == 4095 {
                    let s = t.elapsed().as_secs_f64();
                    eprintln!("  {:.1} GiB in {s:.0}s ({:.0} MiB/s)", raw as f64 / (1u64 << 30) as f64, raw as f64 / MIB as f64 / s);
                }
            }
            Ok((raw, packed))
        },
    )
}

#[derive(Default)]
struct Counters {
    read_bytes: u64,
    read_time: Duration,
    send_bytes: u64,
    send_time: Duration,
    sent_compressed: u64,
}

fn perf(c: &Counters, snapshot: Option<Duration>) -> Value {
    let pair = |size: u64, t: Duration| Value::map([("size", Value::Int(size)), ("time", Value::Int(t.as_nanos() as u64))]);
    let mut m = vec![("read_disk", pair(c.read_bytes, c.read_time)), ("send", pair(c.send_bytes, c.send_time))];
    if let Some(s) = snapshot {
        m.push(("snapshot", pair(0, s)));
    }
    Value::map([("performance", Value::map(m))])
}

#[allow(clippy::too_many_arguments)]
fn send_stream(
    job: &Job,
    logc: &mut Connection,
    up: &mut Connection,
    disks: &[(Disk, Vec<Interval>)],
    plans: &[Vec<Piece>],
    snapshot_time: Duration,
    compress: bool,
    next: &mut dyn FnMut() -> Result<Ready>,
    read: &dyn Fn(Option<usize>),
) -> Result<()> {
    let t0 = Instant::now();
    // Volumes nothing is read from are released now; the others after their last data job.
    read(Some(usize::MAX));
    let mut job_index = 0;
    RUNS_SENT.store(0, Ordering::Relaxed);
    let mut ctr = Counters::default();
    let mut first_perf = Some(snapshot_time);
    let mut last_perf = Instant::now();
    let (mut blocks, mut unchanged, mut sent_raw) = (0u64, 0u64, 0u64);
    let total: u64 = plans.iter().flatten().map(|p| if let Piece::Data { start, end, .. } = p { end - start } else { 0 }).sum();
    let mut progress = crate::state::Progress { pid: std::process::id(), phase: "sending".into(), total, ..Default::default() };
    progress.save();
    crate::ui::progress(0, total, 0);
    let (mut last_progress, mut last_done) = (Instant::now(), 0);
    let mut throttle = Throttle::default();
    for ((d, _), plan) in disks.iter().zip(plans) {
        let image = d.image_name();
        let mut pending: Option<Run> = None;
        for piece in plan {
            if crate::control::should_stop() {
                return Err(Error::Protocol("backup cancelled".into()));
            }
            match piece {
                Piece::Log(t, a) => job.log(logc, *t, Some(a)),
                Piece::Run(r) => {
                    let mut o = r.start;
                    while o < r.end {
                        let e = (o + MAX_UNUSED_RUN).min(r.end);
                        push_run(up, &image, &mut pending, Run { start: o, end: e, ..*r })?;
                        o = e;
                    }
                }
                Piece::Data { start, end, cbt, check } => {
                    let ready = next()?;
                    read(Some(job_index));
                    job_index += 1;
                    ctr.read_time += ready.read_time;
                    ctr.read_bytes += ready.len;
                    progress.done += ready.len;
                    if last_progress.elapsed() > Duration::from_secs(2) {
                        progress.rate = ((progress.done - last_done) as f64 / last_progress.elapsed().as_secs_f64()) as u64;
                        progress.save();
                        crate::ui::progress(progress.done, progress.total, progress.rate);
                        (last_progress, last_done) = (Instant::now(), progress.done);
                    }
                    if ready.unchanged {
                        unchanged += 1;
                        // Taken from the previous version: an area outside the volumes too.
                        let cbt = *cbt || matches!(check, Some(Check::Raw));
                        let r = Run { start: *start, end: *end, used: true, changed: false, cbt };
                        push_run(up, &image, &mut pending, r)?;
                        continue;
                    }
                    if let Some(p) = pending.take() {
                        send_run(up, &image, &p)?;
                    }
                    ctr.sent_compressed += ready.packed.len() as u64;
                    blocks += 1;
                    sent_raw += ready.len;
                    let msg = Value::map([
                        ("buffer", Value::Buffer(ready.packed)),
                        ("changed", Value::Int(1)),
                        ("compressed", Value::Int(compress as u64)),
                        ("image_name", Value::str(image.clone())),
                        ("is_interval_cbt", Value::Int(*cbt as u64)),
                        ("length", Value::Int(ready.len)),
                        ("offset", Value::Int(*start)),
                        ("used", Value::Int(1)),
                    ]);
                    let ts = Instant::now();
                    let packed_len = msg.get("buffer").map_or(0, |b| match b {
                        Value::Buffer(b) => b.len() as u64,
                        _ => 0,
                    });
                    up.send(&msg)?;
                    throttle.sent(packed_len);
                    ctr.send_time += ts.elapsed();
                    ctr.send_bytes += ready.len;
                }
            }
            if let Some(snap) = first_perf.take_if(|_| ctr.send_bytes > 0) {
                up.send(&perf(&ctr, Some(snap)))?;
                ctr = Counters { sent_compressed: ctr.sent_compressed, ..Default::default() };
                last_perf = Instant::now();
            }
            if last_perf.elapsed() > Duration::from_secs(5) {
                up.send(&perf(&ctr, None))?;
                ctr = Counters { sent_compressed: ctr.sent_compressed, ..Default::default() };
                last_perf = Instant::now();
            }
        }
        if let Some(p) = pending.take() {
            send_run(up, &image, &p)?;
        }
    }
    read(None);
    up.send(&perf(&ctr, None))?;
    eprintln!("all pieces sent after {:.1}s ({blocks} with data, {runs} without), waiting for the server", t0.elapsed().as_secs_f64(), runs = RUNS_SENT.load(Ordering::Relaxed));
    crate::state::Progress { phase: "finishing".into(), done: progress.total, ..progress }.save();
    let secs = t0.elapsed().as_secs();
    let rate = sent_raw.checked_div(secs).map_or(String::new(), |r| format!(" · {}/s", crate::ui::size(r)));
    crate::ui::sent(&format!(
        "{} sent ({} compressed) in {}{rate}",
        crate::ui::size(sent_raw),
        crate::ui::size(ctr.sent_compressed),
        crate::ui::fmt_duration(secs)
    ));
    crate::ui::busy("the server is checking the version");
    up.send(&Value::map([("close", Value::Int(1))]))?;
    // The server checks the version before it answers (up to an hour seen as reasonable): a
    // cancel or SIGTERM meanwhile still stops the backup.
    let deadline = Instant::now() + Duration::from_secs(3600);
    while !up.wait_readable(Duration::from_secs(1))? {
        if crate::control::cancelled() {
            return Err(Error::Protocol("backup cancelled".into()));
        }
        if Instant::now() > deadline {
            return Err(Error::Protocol("the server did not answer the stream's close within an hour".into()));
        }
    }
    let r = up.recv()?;
    if r.get("close").and_then(Value::as_int) != Some(1) {
        return Err(Error::Protocol(format!("unexpected stream close: {r:?}")));
    }
    eprintln!(
        "stream closed: {blocks} pieces sent ({:.1} MiB, {:.1} MiB compressed), {unchanged} read and unchanged",
        sent_raw as f64 / MIB as f64,
        ctr.sent_compressed as f64 / MIB as f64
    );
    Ok(())
}

/// Bandwidth limit set in the console (`control::bandwidth`, bytes per second): after each
/// message, sleeps as needed to keep the average rate under the limit.
#[derive(Default)]
struct Throttle {
    since: Option<(Instant, u64)>,
    bytes: u64,
}

impl Throttle {
    fn sent(&mut self, n: u64) {
        let limit = crate::control::bandwidth();
        // Restart the measure when the limit changes.
        if self.since.is_none_or(|(_, l)| l != limit) {
            self.since = (limit > 0).then(|| (Instant::now(), limit));
            self.bytes = 0;
        }
        let Some((start, _)) = self.since else { return };
        self.bytes += n;
        let due = Duration::from_secs_f64(self.bytes as f64 / limit as f64);
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
    }
}

static RUNS_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn send_run(up: &mut Connection, image: &str, r: &Run) -> Result<()> {
    RUNS_SENT.fetch_add(1, Ordering::Relaxed);
    up.send(&Value::map([
        ("changed", Value::Int(r.changed as u64)),
        ("changed_length", Value::Int(0)),
        ("image_name", Value::str(image)),
        ("is_interval_cbt", Value::Int(r.cbt as u64)),
        ("length", Value::Int(r.end - r.start)),
        ("offset", Value::Int(r.start)),
        ("used", Value::Int(r.used as u64)),
    ]))
}

/// Queues a piece without data: merges it with the previous one if contiguous with the same flags.
fn push_run(up: &mut Connection, image: &str, pending: &mut Option<Run>, r: Run) -> Result<()> {
    if let Some(p) = pending.as_mut()
        && p.end == r.start
        && (p.used, p.changed, p.cbt) == (r.used, r.changed, r.cbt)
        && r.end - p.start <= MAX_UNUSED_RUN
    {
        p.end = r.end;
        return Ok(());
    }
    if let Some(p) = pending.take() {
        send_run(up, image, &p)?;
    }
    *pending = Some(r);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(start: u64, end: u64) -> Piece {
        Piece::Data { start, end, cbt: true, check: None }
    }

    fn run(start: u64, end: u64) -> Piece {
        Piece::Run(Run { start, end, used: true, changed: false, cbt: true })
    }

    fn shape(pieces: &[Piece]) -> Vec<(char, u64, u64)> {
        pieces
            .iter()
            .map(|p| match *p {
                Piece::Data { start, end, .. } => ('d', start, end),
                Piece::Run(r) => ('r', r.start, r.end),
                Piece::Log(..) => ('l', 0, 0),
            })
            .collect()
    }

    #[test]
    fn areas_unchanged_since_the_base_are_settled_before_sending() {
        let path = std::env::temp_dir().join(format!("abb-settle-{}", std::process::id()));
        let piece = |n: u64| vec![n as u8 + 1; MIB as usize];
        std::fs::write(&path, (0..4).flat_map(piece).collect::<Vec<u8>>()).unwrap();
        let devs = match Device::open(&path) {
            Ok(d) => [d],
            // No O_DIRECT on this filesystem.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => return std::fs::remove_file(&path).unwrap(),
            Err(e) => panic!("{e}"),
        };
        let digest = |n: u64| xxhash_rust::xxh3::xxh3_64(&piece(n)).max(1);
        let plan = || vec![(0..4).map(|n| Piece::Data { start: n * MIB, end: (n + 1) * MIB, cbt: false, check: Some(Check::Raw) }).collect::<Vec<_>>()];
        let raws = |prev: Vec<(u64, u64)>| RawTables { prev: vec![prev.into_iter().collect()], cur: Mutex::new(vec![Default::default()]), owner: String::new() };
        let to_send = |plans: &[Vec<Piece>]| plans[0].iter().filter_map(|p| if let Piece::Data { start, .. } = p { Some(start / MIB) } else { None }).collect::<Vec<_>>();
        // Piece 1 changed, piece 3 was not in the base.
        let (mut plans, base) = (plan(), raws(vec![(0, digest(0)), (MIB, digest(9)), (2 * MIB, digest(2))]));
        settle_from(&mut plans, &devs, &base, || false).unwrap();
        assert_eq!(to_send(&plans), [1, 3]);
        assert!(plans[0].iter().all(|p| !matches!(p, Piece::Run(r) if !r.used || r.changed)));
        // The settled ones keep their digests; the others get theirs when they are sent.
        assert_eq!(base.cur.lock().unwrap()[0], [(0, digest(0)), (2 * MIB, digest(2))].into_iter().collect());
        // No base: nothing is read. A stop request ends it.
        let mut plans = plan();
        settle_from(&mut plans, &devs, &raws(vec![]), || true).unwrap();
        assert_eq!(to_send(&plans), [0, 1, 2, 3]);
        assert!(settle_from(&mut plans, &devs, &base, || true).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pieces_meet_on_the_4096_grid() {
        // Partition ending at 21474819584 (not a multiple of 4096), then the backup GPT up to the
        // end of a 20 GiB disk, as in the capture of the official agent.
        let (pend, size) = (21474819584u64, 21474836480u64);
        let last = pend - pend % 65536;
        let plan = vec![
            run(last - 2 * 65536, last),
            data(last, pend),
            Piece::Log(LOG_VOLUME_DONE, "/".into()),
            Piece::Data { start: pend, end: size, cbt: false, check: Some(Check::Raw) },
        ];
        let got = shape(&align(plan));
        assert_eq!(
            got,
            [('r', last - 2 * 65536, last), ('d', last, 21474816000), ('l', 0, 0), ('d', 21474816000, 21474820096), ('d', 21474820096, size)]
        );
        for (_, s, e) in got.into_iter().filter(|p| p.0 != 'l') {
            assert!(s % 4096 == 0 && (e % 4096 == 0 || e == size));
        }
    }

    #[test]
    fn small_pieces_inside_a_cell_are_taken_in() {
        let plan = vec![run(0, 8192), data(8192, 8704), run(8704, 9216), run(9216, 16384)];
        assert_eq!(shape(&align(plan)), [('r', 0, 8192), ('d', 8192, 12288), ('r', 12288, 16384)]);
        // Already aligned: unchanged.
        let plan = vec![run(0, 8192), data(8192, 65536)];
        assert_eq!(shape(&align(plan)), [('r', 0, 8192), ('d', 8192, 65536)]);
    }
}
