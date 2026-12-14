//! The verify pass (plan §3.3): uncached readback of every `written`
//! destination file and, in `source+dest`, an independent uncached second
//! read of the source. One thread per device; results are committed to the
//! journal one by one as they arrive.
//!
//! A destination mismatch (or read error) deletes that copy and sends the
//! file back to `pending` for one re-copy. A second failure is final:
//! "suspect destination hardware".

use crate::engine::Ctx;
use crate::journal::{DestState, FdState};
use crate::speed::Meter;
use crate::{Event, JobError, Stage, Throttle, VerifyMode};
use crossbeam_channel::unbounded;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::{AlignedBuf, CacheBypass};

/// Write attempts allowed per file and destination (1 copy + 1 re-copy).
const MAX_WRITE_ATTEMPTS: u32 = 2;
/// How long a pause or cancel waits for readers stuck on a drive.
const STOP_GRACE: Duration = Duration::from_secs(3);
const SOURCE_READ_ATTEMPTS: u32 = 3;

/// `None` = the source; `Some(d)` = destination `d`.
type Who = Option<usize>;
type Outcome = io::Result<(Digest, CacheBypass)>;

fn hash_file(
    io: &dyn crate::io::Io,
    path: &std::path::Path,
    algo: HashAlgo,
    buf: &mut AlignedBuf,
    done: &AtomicU64,
    stop: &AtomicBool,
    meter: &Meter,
) -> Option<Outcome> {
    let mut r = match io.open_read(path) {
        Ok(r) => r,
        Err(e) => return Some(Err(e)),
    };
    let mut h = algo.hasher();
    meter.begin_file(r.size());
    let end = loop {
        if stop.load(Ordering::Relaxed) {
            break None;
        }
        let read = meter.chunk(|| r.read_chunk(buf), |x| *x.as_ref().unwrap_or(&0) as u64);
        match read {
            Ok(0) => break Some(Ok(())),
            Ok(n) => {
                h.update(buf);
                done.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e) => break Some(Err(e)),
        }
    };
    meter.end_file(matches!(end, Some(Ok(()))));
    end.map(|x| x.map(|()| (h.finish(), r.bypass())))
}

pub(crate) fn verify_pass(ctx: &mut Ctx) -> Result<(), JobError> {
    let started = Instant::now();
    let n_dest = ctx.data.dests.len();
    let mut lists: Vec<(Who, Vec<(usize, PathBuf)>)> = Vec::new();
    for d in 0..n_dest {
        if !ctx.dest_active(d) {
            continue;
        }
        let root = &ctx.data.dests[d].root;
        let list: Vec<_> = ctx
            .data
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.dests[d].state == FdState::Written && f.source_hash.is_some())
            .map(|(i, f)| (i, root.join(&f.rel)))
            .collect();
        if !list.is_empty() {
            lists.push((Some(d), list));
        }
    }
    if ctx.data.job.mode == VerifyMode::SourceDest {
        let src = &ctx.data.job.source;
        let list: Vec<_> = ctx
            .data
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.source_hash.is_some()
                    && f.source_verify_hash.is_none()
                    && f.source_error.is_none()
            })
            .map(|(i, f)| (i, src.join(&f.rel)))
            .collect();
        if !list.is_empty() {
            lists.push((None, list));
        }
    }
    if lists.is_empty() {
        return Ok(());
    }
    let to_read: u64 = lists
        .iter()
        .flat_map(|(_, l)| l.iter().map(|(i, _)| ctx.data.files[*i].size))
        .sum();

    let done = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = unbounded::<(Who, usize, Outcome)>();
    let mut handles = Vec::new();
    let mut meters: Vec<(Who, Arc<Meter>)> = Vec::new();
    for (who, list) in lists {
        let meter = Arc::new(Meter::new(ctx.opts.slow_drive.clone()));
        meters.push((who, Arc::clone(&meter)));
        let (done, stop, tx) = (Arc::clone(&done), Arc::clone(&stop), tx.clone());
        let io = Arc::clone(&ctx.opts.io);
        let (algo, chunk, backoff) = (
            ctx.data.job.algo(),
            ctx.data.job.chunk_size,
            ctx.opts.retry_backoff,
        );
        handles.push(
            std::thread::Builder::new()
                .name(format!("verify-{who:?}"))
                .spawn(move || {
                    let mut buf = AlignedBuf::new(chunk);
                    for (i, path) in list {
                        // The source gets read retries (plan §5.2); a
                        // destination read error is handled by a re-copy.
                        let attempts = if who.is_none() {
                            SOURCE_READ_ATTEMPTS
                        } else {
                            1
                        };
                        let mut res = None;
                        for a in 0..attempts {
                            res = hash_file(&*io, &path, algo, &mut buf, &done, &stop, &meter);
                            match &res {
                                Some(Err(_)) if a + 1 < attempts => {
                                    std::thread::sleep(backoff * 2u32.pow(a));
                                }
                                _ => break,
                            }
                        }
                        match res {
                            Some(r) => {
                                if tx.send((who, i, r)).is_err() {
                                    return;
                                }
                            }
                            None => return, // stopped
                        }
                    }
                })
                .expect("spawn verifier"),
        );
    }
    drop(tx);

    let mut throttle = Throttle::new();
    let mut stop_seen: Option<Instant> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((who, i, r)) => apply(ctx, who, i, r)?,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
        if ctx.check_control() {
            stop.store(true, Ordering::Relaxed);
            // A drive that stopped answering keeps its reader blocked: a
            // pause or cancel doesn't wait for it. Its files stay `written`
            // (not verified); the stuck thread is left to end on its own.
            if stop_seen.get_or_insert_with(Instant::now).elapsed() >= STOP_GRACE {
                break;
            }
        }
        if throttle.ready() {
            for (who, m) in &meters {
                ctx.check_speed(Stage::Verify, *who, m);
            }
            ctx.emit(Event::Progress {
                stage: Stage::Verify,
                done_bytes: done.load(Ordering::Relaxed),
                total_bytes: to_read,
            });
        }
    }
    for h in handles {
        if stop_seen.is_none() || h.is_finished() {
            h.join().expect("verifier panicked");
        }
    }
    ctx.emit(Event::Progress {
        stage: Stage::Verify,
        done_bytes: done.load(Ordering::Relaxed),
        total_bytes: to_read,
    });
    ctx.verify_time += started.elapsed();
    Ok(())
}

fn apply(ctx: &mut Ctx, who: Who, i: usize, r: Outcome) -> Result<(), JobError> {
    let path = ctx.data.files[i].rel.to_string_lossy().into_owned();
    let expected = ctx.data.files[i]
        .source_hash
        .clone()
        .expect("only hashed files are verified");
    match who {
        Some(d) => {
            if !ctx.dest_active(d) {
                return Ok(()); // dropped out meanwhile; stays `written`
            }
            let problem = match r {
                Ok((digest, b)) => {
                    ctx.note_bypass(b);
                    if digest == expected && ctx.data.files[i].source_error.is_some() {
                        // Matches a hash of a source read that failed.
                        return ctx.demote_copies(i);
                    }
                    let rel = &ctx.data.files[i].rel;
                    let grown = digest != expected
                        && crate::mhl::chain_grew_from(
                            rel,
                            &ctx.data.job.source.join(rel),
                            &ctx.data.dests[d].root.join(rel),
                        );
                    if digest == expected || grown {
                        let fd = &mut ctx.data.files[i].dests[d];
                        fd.state = FdState::Verified;
                        fd.hash = Some(digest);
                        fd.error = None;
                        return ctx.save_file(i, &[d]);
                    }
                    let msg = format!(
                        "checksum mismatch on readback: expected {}, got {}",
                        expected.hex(),
                        digest.hex()
                    );
                    ctx.data.files[i].dests[d].hash = Some(digest);
                    msg
                }
                Err(e) => {
                    let root = ctx.data.dests[d].root.clone();
                    if !ctx.opts.io.is_present(&root) {
                        return ctx.dest_unavailable(
                            d,
                            DestState::Lost,
                            format!("lost during verify: {e}"),
                        );
                    }
                    format!("read error during verify: {e}")
                }
            };
            if ctx.data.files[i].dests[d].preexisting {
                // Not ours: never deleted, never overwritten, never re-copied.
                let reason = format!(
                    "a different file with this name was already at the destination \
                     ({problem}); it was left untouched. Move it away and resume, or \
                     offload into a new folder (--existing suffix)"
                );
                let fd = &mut ctx.data.files[i].dests[d];
                fd.state = FdState::Failed;
                fd.error = Some(reason.clone());
                ctx.save_file(i, &[d])?;
                ctx.emit(Event::FileFailed {
                    path,
                    destination: Some(d),
                    reason,
                });
                return Ok(());
            }
            let attempts = ctx.data.files[i].dests[d].attempts;
            if attempts < MAX_WRITE_ATTEMPTS {
                // Delete the bad copy (ours: written by this job) and re-copy.
                let final_path = ctx.data.dests[d].root.join(&ctx.data.files[i].rel);
                let _ = std::fs::remove_file(&final_path);
                let fd = &mut ctx.data.files[i].dests[d];
                fd.state = FdState::Pending;
                fd.error = Some(problem.clone());
                ctx.save_file(i, &[d])?;
                ctx.log("recopy", &format!("{path} dest {d}: {problem}"))?;
                ctx.emit(Event::Retry {
                    path,
                    destination: Some(d),
                    attempt: attempts,
                    reason: format!("{problem}; copying again"),
                });
            } else {
                let reason = format!(
                    "{problem} (after {attempts} copies): suspect the destination drive, cable or port"
                );
                let fd = &mut ctx.data.files[i].dests[d];
                fd.state = FdState::Failed;
                fd.error = Some(reason.clone());
                ctx.save_file(i, &[d])?;
                ctx.emit(Event::FileFailed {
                    path,
                    destination: Some(d),
                    reason,
                });
            }
        }
        None => {
            let reason = match r {
                Ok((digest, b)) => {
                    ctx.note_bypass(b);
                    let ok = digest == expected;
                    ctx.data.files[i].source_verify_hash = Some(digest.clone());
                    if ok {
                        return ctx.save_file(i, &[]);
                    }
                    // Never pick a "winning" read (plan §3.3).
                    format!(
                        "source read is unstable: second read gave {}, copy stream gave {}. \
                         Swap reader/cable/port and re-run.",
                        digest.hex(),
                        expected.hex()
                    )
                }
                Err(e) => {
                    if !ctx.source_present() {
                        ctx.pause(format!(
                            "source {} disappeared during verification: re-insert the card and resume",
                            ctx.data.job.source.display()
                        ));
                        return Ok(());
                    }
                    format!("source verify read failed after {SOURCE_READ_ATTEMPTS} attempts: {e}")
                }
            };
            ctx.data.files[i].source_error = Some(reason.clone());
            ctx.save_file(i, &[])?;
            ctx.demote_copies(i)?;
            ctx.emit(Event::FileFailed {
                path,
                destination: None,
                reason,
            });
        }
    }
    Ok(())
}

/// A file that fails readback on every destination points at the source read
/// or host RAM, not the drives (plan §5.3).
pub(crate) fn flag_all_destination_mismatches(ctx: &mut Ctx) -> Result<(), JobError> {
    if ctx.data.dests.len() < 2 {
        return Ok(());
    }
    for i in 0..ctx.data.files.len() {
        let f = &ctx.data.files[i];
        let all = f.source_error.is_none()
            && f.dests.iter().all(|fd| {
                fd.state == FdState::Failed
                    && fd
                        .error
                        .as_deref()
                        .is_some_and(|e| e.starts_with("checksum mismatch"))
            });
        if all {
            let reason =
                "checksum mismatch on ALL destinations: suspect the source read or host RAM"
                    .to_string();
            ctx.data.files[i].source_error = Some(reason.clone());
            ctx.save_file(i, &[])?;
            ctx.demote_copies(i)?;
            ctx.emit(Event::FileFailed {
                path: ctx.data.files[i].rel.to_string_lossy().into_owned(),
                destination: None,
                reason,
            });
        }
    }
    Ok(())
}
