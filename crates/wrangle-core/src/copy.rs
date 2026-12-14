//! The copy pass: read the source once, fan out to every destination that
//! still needs the file and to the hasher (plan §3.2).
//!
//! ```text
//!            ┌─► hasher            (H_src)
//! reader ────┼─► dest 0 writer ─► temp ─► full flush ─► no-replace rename
//!            └─► dest N writer ─► …
//! ```
//!
//! The reader runs on the calling thread and owns the journal. Each consumer
//! has a bounded channel, so the reader runs at the speed of the slowest
//! consumer and memory is bounded by the buffer pool. A failing destination
//! keeps draining its channel, so it never stalls the others.
//!
//! Journal discipline: a file is marked `writing` (committed) before its first
//! byte is sent, and `written` only after every targeted writer has flushed
//! and renamed it and the hasher has produced `H_src`.

use crate::engine::Ctx;
use crate::io::{SharedIo, WriteFile};
use crate::journal::{DestState, FdState};
use crate::speed::Meter;
use crate::{Event, JobError, Stage, Throttle};
use crossbeam_channel::{bounded, unbounded, Receiver, SendTimeoutError, Sender};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use wrangle_hash::{Digest, HashAlgo, MultiHasher};
use wrangle_io::{BufPool, PooledBuf, SyncMethod};

const CHANNEL_DEPTH: usize = 4;
const READ_ATTEMPTS: u32 = 3;
/// Writes of one file to one destination before it counts as failed.
const WRITE_ATTEMPTS: u32 = 2;
/// While waiting for a drive, how often to check whether it is slow.
const SPEED_CHECK: Duration = Duration::from_millis(500);

enum Msg {
    Begin(usize),
    Data(Arc<PooledBuf>),
    /// `true`: the source was read completely and did not change.
    End(bool),
}

enum WriteResult {
    Done(SyncMethod),
    Failed(String),
    /// The destination itself dropped out (unplugged, full). The file stays
    /// pending for that destination.
    Unavailable(DestState, String),
    /// The source failed or the job stopped; the temp file was removed.
    Aborted,
}

struct InFlight {
    targets: Vec<usize>,
    results: Vec<(usize, WriteResult)>,
    /// All algorithms of the job, the verification one first.
    hash: Option<Option<Vec<Digest>>>,
}

impl InFlight {
    fn complete(&self) -> bool {
        self.hash.is_some() && self.results.len() == self.targets.len()
    }
}

struct Pipeline {
    senders: Vec<Option<Sender<Msg>>>,
    hasher: Option<Sender<Msg>>,
    res_rx: Receiver<(usize, usize, WriteResult)>,
    hash_rx: Receiver<(usize, Option<Vec<Digest>>)>,
    /// Worker threads: the destination they write to, `None` for the hasher.
    handles: Vec<(Option<usize>, std::thread::JoinHandle<()>)>,
    unavailable: Arc<Vec<AtomicBool>>,
    inflight: BTreeMap<usize, InFlight>,
    source_meter: Meter,
    /// Per destination.
    meters: Vec<Arc<Meter>>,
    /// Per destination: given up on after a pause or cancel because it stopped
    /// answering. Its thread is left to finish on its own, never joined, and
    /// anything it still sends is ignored.
    abandoned: Vec<bool>,
    /// When a pause or cancel was first seen while waiting for the drives.
    stop_seen: Option<Instant>,
}

/// How long a pause or cancel waits for a destination that doesn't answer
/// before giving up on it for this run.
const STOP_GRACE: Duration = Duration::from_secs(3);

impl Pipeline {
    /// After a pause or cancel, true once the drives had `STOP_GRACE` to
    /// answer.
    fn stop_overdue(&mut self, ctx: &mut Ctx) -> bool {
        if !ctx.check_control() {
            return false;
        }
        self.stop_seen.get_or_insert_with(Instant::now).elapsed() >= STOP_GRACE
    }

    /// Gives up on destination `d` for this run: it stopped answering and a
    /// pause or cancel can't wait for it. Its files in flight end as
    /// "unavailable": nothing is claimed for them, and resume checks
    /// whatever the stuck thread may still put there.
    fn abandon(&mut self, d: usize) {
        if self.abandoned[d] {
            return;
        }
        self.abandoned[d] = true;
        self.senders[d] = None;
        self.unavailable[d].store(true, Ordering::SeqCst);
        for f in self.inflight.values_mut() {
            if f.targets.contains(&d) && !f.results.iter().any(|(x, _)| *x == d) {
                f.results.push((
                    d,
                    WriteResult::Unavailable(
                        DestState::Lost,
                        "stopped responding; reconnect it and resume".into(),
                    ),
                ));
            }
        }
    }

    /// Gives up on every destination that still owes a result.
    fn abandon_stuck(&mut self) {
        let stuck: Vec<usize> = self
            .inflight
            .values()
            .flat_map(|f| {
                f.targets
                    .iter()
                    .copied()
                    .filter(|d| !f.results.iter().any(|(x, _)| x == d))
            })
            .collect();
        for d in stuck {
            self.abandon(d);
        }
    }

    fn check_speeds(&self, ctx: &mut Ctx) {
        ctx.check_speed(Stage::Copy, None, &self.source_meter);
        for (d, m) in self.meters.iter().enumerate() {
            ctx.check_speed(Stage::Copy, Some(d), m);
        }
    }
}

pub(crate) fn copy_pass(ctx: &mut Ctx, dirs: &[PathBuf]) -> Result<(), JobError> {
    let n_dest = ctx.data.dests.len();
    let work: Vec<usize> = (0..ctx.data.files.len())
        .filter(|&i| {
            let f = &ctx.data.files[i];
            f.source_error.is_none()
                && ((0..n_dest).any(|d| f.dests[d].state == FdState::Pending && ctx.dest_active(d))
                    || needs_hash_only(ctx, i))
        })
        .collect();
    if work.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    let total: u64 = work.iter().map(|&i| ctx.data.files[i].size).sum();

    let mut p = spawn(ctx);
    let pool = BufPool::new(
        ctx.data.job.buffers.max(CHANNEL_DEPTH + 2),
        ctx.data.job.chunk_size,
    );
    let mut done = 0u64;
    let mut throttle = Throttle::new();

    'files: for &idx in &work {
        if ctx.check_control() {
            break;
        }
        absorb(ctx, &mut p, false)?;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let targets: Vec<usize> = (0..n_dest)
                .filter(|&d| {
                    ctx.data.files[idx].dests[d].state == FdState::Pending
                        && ctx.dest_active(d)
                        && !p.unavailable[d].load(Ordering::SeqCst)
                })
                .collect();
            // Nothing to write, but files already on a destination (merge)
            // need `H_src` to be checked against: read and hash only.
            if targets.is_empty() && !needs_hash_only(ctx, idx) {
                continue 'files;
            }
            let end = read_file(
                ctx,
                &mut p,
                &pool,
                idx,
                &targets,
                &mut done,
                total,
                &mut throttle,
            )?;
            match end {
                ReadEnd::Ok | ReadEnd::Changed => continue 'files,
                ReadEnd::Stopped => break 'files,
                ReadEnd::Error(e) => {
                    // Settle this attempt (temp files removed) before retrying.
                    absorb_until(ctx, &mut p, idx)?;
                    if !ctx.source_present() {
                        let reason = format!(
                            "source {} disappeared: re-insert the card and resume",
                            ctx.data.job.source.display()
                        );
                        ctx.pause(reason);
                        break 'files;
                    }
                    let path = ctx.data.files[idx].rel.to_string_lossy().into_owned();
                    if attempt < READ_ATTEMPTS {
                        ctx.emit(Event::Retry {
                            path,
                            destination: None,
                            attempt,
                            reason: format!("read error: {e}"),
                        });
                        let wait = ctx.opts.retry_backoff * 2u32.pow(attempt - 1);
                        if sleep_unless_stopped(ctx, wait) {
                            break 'files;
                        }
                        continue;
                    }
                    let reason = format!("read error after {READ_ATTEMPTS} attempts: {e}");
                    fail_source(ctx, idx, reason)?;
                    continue 'files;
                }
            }
        }
    }

    // Close the pipeline and settle every result.
    p.senders.clear();
    p.hasher = None;
    // The last files may still be flushing: keep an eye on the drives.
    loop {
        absorb(ctx, &mut p, false)?;
        let live = |(d, h): &(Option<usize>, std::thread::JoinHandle<()>)| {
            !h.is_finished() && !d.is_some_and(|d| p.abandoned[d])
        };
        if p.inflight.is_empty() || !p.handles.iter().any(live) {
            break;
        }
        if !wait_one(&mut p, SPEED_CHECK) {
            p.check_speeds(ctx);
            if p.stop_overdue(ctx) {
                p.abandon_stuck();
            }
        }
    }
    for (d, h) in std::mem::take(&mut p.handles) {
        if d.is_some_and(|d| p.abandoned[d]) {
            continue; // stuck in a call to its drive: left to end on its own
        }
        h.join().expect("copy worker panicked");
    }
    absorb(ctx, &mut p, true)?;
    debug_assert!(p.inflight.is_empty());

    // Make the renames durable: flush every folder written into, once.
    for d in 0..n_dest {
        if !ctx.dest_active(d) {
            continue;
        }
        let root = ctx.data.dests[d].root.clone();
        let mut folders: Vec<PathBuf> = dirs.iter().map(|x| root.join(x)).collect();
        folders.sort();
        folders.insert(0, root.clone());
        for dir in folders.iter().rev() {
            if let Err(e) = ctx.opts.io.sync_dir(dir) {
                use std::io::ErrorKind as K;
                if !ctx.opts.io.is_present(&root) {
                    let reason = format!("lost while flushing folders: {e}");
                    ctx.dest_unavailable(d, DestState::Lost, reason)?;
                } else if matches!(e.kind(), K::Unsupported | K::InvalidInput) {
                    // Some file systems (network shares, some FUSE drivers)
                    // can't flush a folder at all; the files themselves were
                    // flushed, and a non-durable rename is caught on resume.
                    ctx.log("dir_sync_unsupported", &format!("{}: {e}", dir.display()))?;
                } else {
                    // The drive failed to make the new names durable: its
                    // copies can't count until a resume checks them again.
                    let reason = format!(
                        "could not flush the folder {} ({e}); check the drive, then resume",
                        dir.display()
                    );
                    ctx.dest_unavailable(d, DestState::Lost, reason)?;
                }
                break;
            }
        }
    }

    ctx.emit(Event::Progress {
        stage: Stage::Copy,
        done_bytes: done,
        total_bytes: total,
    });
    ctx.copy_time += started.elapsed();
    Ok(())
}

enum ReadEnd {
    Ok,
    /// Source changed (size at open, or modified during the read): file failed.
    Changed,
    Stopped,
    Error(io::Error),
}

#[allow(clippy::too_many_arguments)]
fn read_file(
    ctx: &mut Ctx,
    p: &mut Pipeline,
    pool: &BufPool,
    idx: usize,
    targets: &[usize],
    done: &mut u64,
    total: u64,
    throttle: &mut Throttle,
) -> Result<ReadEnd, JobError> {
    let (rel, size, mtime) = {
        let f = &ctx.data.files[idx];
        (f.rel.clone(), f.size, f.mtime)
    };
    let path = ctx.data.job.source.join(&rel);
    let mut reader = match ctx.opts.io.open_read(&path) {
        Ok(r) => r,
        Err(e) => return Ok(ReadEnd::Error(e)),
    };
    ctx.note_bypass(reader.bypass());
    if reader.size() != size {
        fail_source(ctx, idx, "source changed since scan (size)".into())?;
        return Ok(ReadEnd::Changed);
    }

    // Commit `writing` before the first byte goes out.
    for &d in targets {
        ctx.data.files[idx].dests[d].state = FdState::Writing;
    }
    ctx.save_file(idx, targets)?;
    p.inflight.insert(
        idx,
        InFlight {
            targets: targets.to_vec(),
            results: Vec::new(),
            hash: None,
        },
    );
    send(ctx, p, targets, || Msg::Begin(idx));
    p.source_meter.begin_file(size);

    let mut file_done = 0u64;
    let end = loop {
        if ctx.check_control() {
            break ReadEnd::Stopped;
        }
        let mut buf = pool.take();
        let read = p.source_meter.chunk(
            || reader.read_chunk(&mut buf),
            |r| *r.as_ref().unwrap_or(&0) as u64,
        );
        match read {
            Ok(0) => break ReadEnd::Ok,
            Ok(n) => {
                file_done += n as u64;
                let shared = Arc::new(buf);
                send(ctx, p, targets, || Msg::Data(Arc::clone(&shared)));
                if throttle.ready() {
                    p.check_speeds(ctx);
                    ctx.emit(Event::Progress {
                        stage: Stage::Copy,
                        done_bytes: *done + file_done,
                        total_bytes: total,
                    });
                }
            }
            Err(e) => break ReadEnd::Error(e),
        }
    };
    p.source_meter.end_file(matches!(end, ReadEnd::Ok));
    let end = match end {
        // A reader that ends early (lying EOF, a truncating driver) would
        // otherwise give consistent short copies that verify against their
        // own short hash.
        ReadEnd::Ok if file_done != size => ReadEnd::Error(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("read ended at {file_done} of {size} bytes"),
        )),
        ReadEnd::Ok if !unchanged(&path, size, mtime) => {
            fail_source(ctx, idx, "source modified during copy".into())?;
            ReadEnd::Changed
        }
        other => other,
    };
    send(ctx, p, targets, || Msg::End(matches!(end, ReadEnd::Ok)));
    if matches!(end, ReadEnd::Ok) {
        *done += file_done;
    }
    Ok(end)
}

/// The source of file `idx` must be read for its hash even though no
/// destination needs a copy: some destination already holds it (merge) and
/// waits for `H_src` to compare against.
fn needs_hash_only(ctx: &Ctx, idx: usize) -> bool {
    let f = &ctx.data.files[idx];
    f.source_error.is_none()
        && f.source_hash.is_none()
        && f.dests
            .iter()
            .enumerate()
            .any(|(d, fd)| fd.preexisting && fd.state == FdState::Written && ctx.dest_active(d))
}

fn send(ctx: &mut Ctx, p: &mut Pipeline, targets: &[usize], m: impl Fn() -> Msg) {
    for &d in targets {
        if let Some(s) = p.senders[d].clone() {
            // A consumer only disconnects if its thread panicked; the join
            // surfaces that.
            let mut msg = m();
            while let Err(SendTimeoutError::Timeout(back)) = s.send_timeout(msg, SPEED_CHECK) {
                msg = back;
                p.check_speeds(ctx);
                if p.stop_overdue(ctx) {
                    p.abandon(d);
                    break;
                }
            }
        }
    }
    if let Some(h) = &p.hasher {
        let _ = h.send(m());
    }
}

fn fail_source(ctx: &mut Ctx, idx: usize, reason: String) -> Result<(), JobError> {
    let path = ctx.data.files[idx].rel.to_string_lossy().into_owned();
    ctx.emit(Event::FileFailed {
        path,
        destination: None,
        reason: reason.clone(),
    });
    ctx.data.files[idx].source_error = Some(reason);
    ctx.save_file(idx, &[])
}

/// Sleeps in small steps; returns true if a stop was requested meanwhile.
fn sleep_unless_stopped(ctx: &mut Ctx, d: std::time::Duration) -> bool {
    let until = Instant::now() + d;
    loop {
        if ctx.check_control() {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20).min(until - now));
    }
}

fn unchanged(path: &Path, size: u64, mtime: SystemTime) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.len() == size && m.modified().ok() == Some(mtime),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

fn take_result(p: &mut Pipeline, (idx, d, r): (usize, usize, WriteResult)) {
    // A destination given up on may still answer late: ignored.
    if p.abandoned[d] {
        return;
    }
    p.inflight
        .get_mut(&idx)
        .expect("result for an in-flight file")
        .results
        .push((d, r));
}

fn take_hash(p: &mut Pipeline, (idx, h): (usize, Option<Vec<Digest>>)) {
    p.inflight
        .get_mut(&idx)
        .expect("hash for an in-flight file")
        .hash = Some(h);
}

/// Waits for a result message. Returns false if none came within `t`.
fn wait_one(p: &mut Pipeline, t: Duration) -> bool {
    crossbeam_channel::select! {
        recv(p.res_rx) -> m => if let Ok(m) = m { take_result(p, m) },
        recv(p.hash_rx) -> m => if let Ok(m) = m { take_hash(p, m) },
        default(t) => return false,
    }
    true
}

/// Applies finished results to the journal. With `block`, waits until every
/// in-flight file has settled (the pipeline must be closed first).
fn absorb(ctx: &mut Ctx, p: &mut Pipeline, block: bool) -> Result<(), JobError> {
    loop {
        while let Ok(m) = p.res_rx.try_recv() {
            take_result(p, m);
        }
        while let Ok(m) = p.hash_rx.try_recv() {
            take_hash(p, m);
        }
        let ready: Vec<usize> = p
            .inflight
            .iter()
            .filter(|(_, f)| f.complete())
            .map(|(i, _)| *i)
            .collect();
        for idx in ready {
            let f = p.inflight.remove(&idx).expect("present");
            settle(ctx, idx, f)?;
        }
        if !block || p.inflight.is_empty() {
            return Ok(());
        }
        if !wait_one(p, SPEED_CHECK) {
            p.check_speeds(ctx);
            if p.stop_overdue(ctx) {
                p.abandon_stuck();
            }
        }
    }
}

/// Waits until one specific file has settled (the pipeline stays open).
fn absorb_until(ctx: &mut Ctx, p: &mut Pipeline, idx: usize) -> Result<(), JobError> {
    loop {
        absorb(ctx, p, false)?;
        if !p.inflight.contains_key(&idx) {
            return Ok(());
        }
        if !wait_one(p, SPEED_CHECK) {
            p.check_speeds(ctx);
            if p.stop_overdue(ctx) {
                p.abandon_stuck();
            }
        }
    }
}

fn settle(ctx: &mut Ctx, idx: usize, f: InFlight) -> Result<(), JobError> {
    let hashes = f.hash.expect("complete");
    let hash = hashes.as_ref().map(|v| v[0].clone());
    let path = ctx.data.files[idx].rel.to_string_lossy().into_owned();
    let mut unstable = false;
    if let Some(h) = &hash {
        match ctx.data.files[idx].source_hash.clone() {
            // An earlier run already read this file with a different result.
            Some(prev) if &prev != h => {
                unstable = true;
                let reason = format!(
                    "source read is unstable: this read gave {}, an earlier read gave {}. \
                     Swap reader/cable/port and re-run.",
                    h.hex(),
                    prev.hex()
                );
                ctx.emit(Event::FileFailed {
                    path: path.clone(),
                    destination: None,
                    reason: reason.clone(),
                });
                ctx.data.files[idx].source_error = Some(reason);
            }
            Some(_) => {}
            None => {
                let all = hashes.as_ref().expect("same as hash");
                ctx.data.files[idx].source_hash = Some(h.clone());
                ctx.data.files[idx].other_hashes = all[1..].to_vec();
                // MHL awareness (plan §3.3): the copy-stream hashes must
                // match every hash the card's own MHL history recorded.
                if let Some(reason) = ctx.check_source_history(idx) {
                    unstable = true;
                    ctx.emit(Event::FileFailed {
                        path: path.clone(),
                        destination: None,
                        reason: reason.clone(),
                    });
                    ctx.data.files[idx].source_error = Some(reason);
                }
            }
        }
    }

    let mut unavailable = Vec::new();
    let mut new_sync = Vec::new();
    for (d, r) in f.results {
        let fd = &mut ctx.data.files[idx].dests[d];
        match r {
            WriteResult::Done(m) if hash.is_some() => {
                fd.attempts += 1;
                if unstable {
                    fd.state = FdState::Failed;
                    fd.error = Some("source failed its checks; this copy is not trusted".into());
                } else {
                    fd.state = FdState::Written;
                    fd.error = None;
                }
                new_sync.push((d, m));
            }
            // A writer only renames on End(true), and the hasher then always
            // produces a hash; treat anything else as aborted.
            WriteResult::Done(_) | WriteResult::Aborted => fd.state = FdState::Pending,
            WriteResult::Failed(reason) => {
                fd.attempts += 1;
                // A one-off write, flush or rename error: write it again in
                // the next round. Not when a file is now at the final path:
                // that one is never replaced.
                let root = &ctx.data.dests[d].root;
                let occupied = root
                    .join(&ctx.data.files[idx].rel)
                    .symlink_metadata()
                    .is_ok();
                let fd = &mut ctx.data.files[idx].dests[d];
                if fd.attempts < WRITE_ATTEMPTS && !occupied {
                    fd.state = FdState::Pending;
                    let attempt = fd.attempts;
                    ctx.emit(Event::Retry {
                        path: path.clone(),
                        destination: Some(d),
                        attempt,
                        reason,
                    });
                } else {
                    fd.state = FdState::Failed;
                    fd.error = Some(reason.clone());
                    ctx.emit(Event::FileFailed {
                        path: path.clone(),
                        destination: Some(d),
                        reason,
                    });
                }
            }
            WriteResult::Unavailable(state, reason) => {
                fd.state = FdState::Pending;
                unavailable.push((d, state, reason));
            }
        }
    }
    ctx.save_file(idx, &f.targets)?;
    for (d, m) in new_sync {
        if ctx.data.dests[d].sync_method.is_none() {
            ctx.data.dests[d].sync_method = Some(m);
            ctx.save_dest(d)?;
        }
    }
    for (d, state, reason) in unavailable {
        ctx.dest_unavailable(d, state, reason)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Worker threads
// ---------------------------------------------------------------------------

fn spawn(ctx: &Ctx) -> Pipeline {
    let n_dest = ctx.data.dests.len();
    let (res_tx, res_rx) = unbounded();
    let (hash_tx, hash_rx) = unbounded();
    let unavailable: Arc<Vec<AtomicBool>> =
        Arc::new((0..n_dest).map(|_| AtomicBool::new(false)).collect());
    let entries: Arc<Vec<(PathBuf, SystemTime, u64)>> = Arc::new(
        ctx.data
            .files
            .iter()
            .map(|f| (f.rel.clone(), f.mtime, f.size))
            .collect(),
    );
    let policy = &ctx.opts.slow_drive;
    let meters: Vec<Arc<Meter>> = (0..n_dest)
        .map(|_| Arc::new(Meter::new(policy.clone())))
        .collect();
    let mut senders = Vec::new();
    let mut handles = Vec::new();
    for (d, meter) in meters.iter().enumerate() {
        if !ctx.dest_active(d) {
            senders.push(None);
            continue;
        }
        let (tx, rx) = bounded::<Msg>(CHANNEL_DEPTH);
        senders.push(Some(tx));
        let w = Writer {
            d,
            root: ctx.data.dests[d].root.clone(),
            entries: Arc::clone(&entries),
            io: Arc::clone(&ctx.opts.io),
            unavailable: Arc::clone(&unavailable),
            out: res_tx.clone(),
            meter: Arc::clone(meter),
        };
        handles.push((
            Some(d),
            std::thread::Builder::new()
                .name(format!("writer-{d}"))
                .spawn(move || w.run(rx))
                .expect("spawn writer"),
        ));
    }
    let (htx, hrx) = bounded::<Msg>(CHANNEL_DEPTH);
    let algos = ctx.data.job.algos.clone();
    handles.push((
        None,
        std::thread::Builder::new()
            .name("hasher".into())
            .spawn(move || hasher(&algos, hrx, hash_tx))
            .expect("spawn hasher"),
    ));
    Pipeline {
        senders,
        hasher: Some(htx),
        res_rx,
        hash_rx,
        handles,
        unavailable,
        inflight: BTreeMap::new(),
        source_meter: Meter::new(policy.clone()),
        meters,
        abandoned: vec![false; n_dest],
        stop_seen: None,
    }
}

/// One thread per algorithm when there are several (plan §3.2).
fn hasher(algos: &[HashAlgo], rx: Receiver<Msg>, out: Sender<(usize, Option<Vec<Digest>>)>) {
    let mut mh = if algos.len() > 1 {
        MultiHasher::threaded(algos, CHANNEL_DEPTH)
    } else {
        MultiHasher::new(algos)
    };
    let mut cur: Option<usize> = None;
    for m in rx {
        match m {
            Msg::Begin(i) => {
                if cur.is_some() {
                    mh.finish(); // reset after an unfinished file
                }
                cur = Some(i);
            }
            Msg::Data(b) => {
                if cur.is_some() {
                    mh.update_shared(b);
                }
            }
            Msg::End(ok) => {
                if let Some(i) = cur.take() {
                    let digests = mh.finish();
                    let _ = out.send((i, ok.then_some(digests)));
                }
            }
        }
    }
}

/// The temp file a copy is written to before its rename, in the same folder:
/// `.<name>.wrangle-part`, or `.<hash>.wrangle-part` (30 characters) when
/// that would be longer than a name may be. Any name that passes preflight
/// is then writable. The hash is XXH64 of the final name, so a resume finds
/// the file again.
pub(crate) fn temp_name(final_path: &Path) -> PathBuf {
    let name = final_path.file_name().unwrap_or_default();
    final_path.with_file_name(temp_file_name(name))
}

fn temp_file_name(name: &std::ffi::OsStr) -> String {
    let plain = format!(".{}.wrangle-part", name.to_string_lossy());
    if plain.len() <= 255 && plain.encode_utf16().count() <= 255 {
        plain
    } else {
        let h = wrangle_hash::HashAlgo::Xxh64.digest(name.as_encoded_bytes());
        format!(".{}.wrangle-part", h.hex())
    }
}

/// How long the temp name of a file named `name` is, in `unit`s of `name`'s
/// length `len`: the path check counts it.
pub(crate) fn temp_len(len: usize) -> usize {
    if len + TEMP_EXTRA <= 255 {
        len + TEMP_EXTRA
    } else {
        30
    }
}

/// `.` + `.wrangle-part`.
const TEMP_EXTRA: usize = 14;

struct Writer {
    d: usize,
    root: PathBuf,
    entries: Arc<Vec<(PathBuf, SystemTime, u64)>>,
    io: SharedIo,
    unavailable: Arc<Vec<AtomicBool>>,
    out: Sender<(usize, usize, WriteResult)>,
    meter: Arc<Meter>,
}

struct Current {
    idx: usize,
    file: Option<Box<dyn WriteFile>>,
    temp: PathBuf,
    created: bool,
    problem: Option<WriteResult>,
}

impl Writer {
    /// Classifies an I/O error: is the destination gone or full, or did just
    /// this file fail?
    fn classify(&self, what: &str, e: io::Error) -> WriteResult {
        let msg = format!("{what}: {e}");
        let r = if e.kind() == io::ErrorKind::StorageFull {
            WriteResult::Unavailable(DestState::Full, msg)
        } else if !self.io.is_present(&self.root) {
            WriteResult::Unavailable(DestState::Lost, msg)
        } else {
            WriteResult::Failed(msg)
        };
        if matches!(r, WriteResult::Unavailable(..)) {
            self.unavailable[self.d].store(true, Ordering::SeqCst);
        }
        r
    }

    fn run(self, rx: Receiver<Msg>) {
        let mut cur: Option<Current> = None;
        for m in rx {
            match m {
                Msg::Begin(idx) => cur = Some(self.begin(idx)),
                Msg::Data(buf) => {
                    if let Some(c) = cur.as_mut() {
                        if let Some(f) = c.file.as_mut() {
                            let n = buf.len() as u64;
                            if let Err(e) = self.meter.chunk(|| f.write_all(&buf), |_| n) {
                                c.file = None;
                                c.problem = Some(self.classify("write error", e));
                            }
                        }
                    }
                }
                Msg::End(source_ok) => {
                    let Some(c) = cur.take() else { continue };
                    let result = match (source_ok, c.problem) {
                        (false, Some(WriteResult::Unavailable(s, m))) => {
                            WriteResult::Unavailable(s, m)
                        }
                        (false, _) => WriteResult::Aborted,
                        (true, Some(p)) => p,
                        (true, None) => {
                            let f = c.file.expect("file present without a problem");
                            let (rel, mtime, _) = &self.entries[c.idx];
                            self.finish(f, &c.temp, &self.root.join(rel), *mtime)
                        }
                    };
                    self.meter.end_file(matches!(result, WriteResult::Done(_)));
                    if !matches!(result, WriteResult::Done(_)) && c.created {
                        // Only ever remove a temp file this writer created.
                        let _ = std::fs::remove_file(&c.temp);
                    }
                    let _ = self.out.send((c.idx, self.d, result));
                }
            }
        }
        // Given up on mid-file (the channel closed without an End): the temp
        // file is never renamed, and goes.
        if let Some(c) = cur.filter(|c| c.created) {
            let _ = std::fs::remove_file(&c.temp);
        }
    }

    fn begin(&self, idx: usize) -> Current {
        self.meter.begin_file(self.entries[idx].2);
        let temp = temp_name(&self.root.join(&self.entries[idx].0));
        let mut c = Current {
            idx,
            file: None,
            temp,
            created: false,
            problem: None,
        };
        if self.unavailable[self.d].load(Ordering::SeqCst) {
            c.problem = Some(WriteResult::Aborted);
            return c;
        }
        match self.meter.call(|| self.io.create_new(&c.temp)) {
            Ok(f) => {
                c.file = Some(f);
                c.created = true;
            }
            Err(e) => {
                let what = format!("cannot create {}", c.temp.display());
                c.problem = Some(self.classify(&what, e));
            }
        }
        c
    }

    fn finish(
        &self,
        mut f: Box<dyn WriteFile>,
        temp: &Path,
        final_path: &Path,
        mtime: SystemTime,
    ) -> WriteResult {
        // mtime is set before the flush so it is part of what gets flushed.
        // Some filesystems can't store it exactly (FAT: 2 s); never used for
        // verification (plan §5.3).
        let _ = f.set_modified(mtime);
        let method = match self.meter.flush(|| f.finish()) {
            Ok(m) => m,
            Err(e) => return self.classify("flush failed", e),
        };
        match self
            .meter
            .call(|| self.io.rename_noreplace(temp, final_path))
        {
            Ok(()) => WriteResult::Done(method),
            Err(e) => {
                let what = format!("cannot rename into place {}", final_path.display());
                self.classify(&what, e)
            }
        }
    }
}
