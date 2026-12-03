//! The verify stage (plan §3.3): uncached readback of every destination and,
//! in `source+dest`, an independent uncached second read of the source. All
//! reads run in parallel, one thread per device being read.

use crate::copy::CopyOutput;
use crate::preflight::Plan;
use crate::scan::Scan;
use crate::{
    DestStatus, DestinationResult, Event, FileResult, JobSpec, Outcome, Stage, Throttle, VerifyMode,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::{AlignedBuf, CacheBypass, UncachedReader};

pub(crate) struct Verified {
    pub files: Vec<FileResult>,
    pub destinations: Vec<DestinationResult>,
    pub outcome: Outcome,
    pub cache_bypass: Vec<CacheBypass>,
    pub copy_time: Duration,
    pub verify_time: Duration,
}

/// Uncached read + hash of a whole file.
fn hash_uncached(
    path: &Path,
    algo: HashAlgo,
    buf: &mut AlignedBuf,
    done: &AtomicU64,
) -> Result<(Digest, CacheBypass), String> {
    let mut r = UncachedReader::open(path).map_err(|e| format!("cannot open for verify: {e}"))?;
    let mut h = algo.hasher();
    loop {
        let n = r
            .read_chunk(buf)
            .map_err(|e| format!("read error during verify: {e}"))?;
        if n == 0 {
            break;
        }
        h.update(buf);
        done.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok((h.finish(), r.bypass()))
}

type Job = Vec<(usize, std::path::PathBuf)>;
type Res = Vec<(usize, Result<(Digest, CacheBypass), String>)>;

pub(crate) fn verify(
    spec: &JobSpec,
    scan: &Scan,
    plan: &Plan,
    copy: CopyOutput,
    _total: u64,
    on_event: &mut dyn FnMut(&Event),
) -> Verified {
    let started = Instant::now();
    let mut files = copy.files;
    let n_dest = plan.roots.len();
    let mut bypass: Vec<CacheBypass> = copy.source_bypass.into_iter().collect();

    if spec.mode != VerifyMode::Inline {
        // One work list per device: each destination, plus the source.
        let mut lists: Vec<(Option<usize>, Job)> = Vec::new();
        for (d, root) in plan.roots.iter().enumerate() {
            let list = files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    f.destinations[d].status == DestStatus::Copied && f.source_hash.is_some()
                })
                .map(|(i, _)| (i, root.join(&scan.files[i].rel)))
                .collect();
            lists.push((Some(d), list));
        }
        if spec.mode == VerifyMode::SourceDest {
            let list = files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.source_hash.is_some())
                .map(|(i, _)| (i, spec.source.join(&scan.files[i].rel)))
                .collect();
            lists.push((None, list));
        }
        let to_read: u64 = lists
            .iter()
            .flat_map(|(_, l)| l.iter().map(|(i, _)| files[*i].size))
            .sum();

        let done = Arc::new(AtomicU64::new(0));
        let handles: Vec<_> = lists
            .into_iter()
            .map(|(who, list)| {
                let done = Arc::clone(&done);
                let algo = spec.algo;
                let chunk = spec.chunk_size;
                let h = std::thread::Builder::new()
                    .name(format!("verify-{who:?}"))
                    .spawn(move || {
                        let mut buf = AlignedBuf::new(chunk);
                        list.into_iter()
                            .map(|(i, p)| (i, hash_uncached(&p, algo, &mut buf, &done)))
                            .collect::<Res>()
                    })
                    .expect("spawn verifier");
                (who, h)
            })
            .collect();

        let mut throttle = Throttle::new();
        while handles.iter().any(|(_, h)| !h.is_finished()) {
            if throttle.ready() {
                on_event(&Event::Progress {
                    stage: Stage::Verify,
                    done_bytes: done.load(Ordering::Relaxed),
                    total_bytes: to_read,
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        on_event(&Event::Progress {
            stage: Stage::Verify,
            done_bytes: done.load(Ordering::Relaxed),
            total_bytes: to_read,
        });

        for (who, h) in handles {
            let results = h.join().expect("verifier panicked");
            for (i, r) in results {
                let f = &mut files[i];
                let expected = f
                    .source_hash
                    .clone()
                    .expect("only hashed files are verified");
                match (who, r) {
                    (Some(d), Ok((digest, b))) => {
                        if !bypass.contains(&b) {
                            bypass.push(b);
                        }
                        f.destinations[d].status = if digest == expected {
                            DestStatus::Verified
                        } else {
                            // Phase 0: no automatic re-copy yet (plan §3.3).
                            DestStatus::Failed(format!(
                                "checksum mismatch on readback: expected {}, got {}",
                                expected.hex(),
                                digest.hex()
                            ))
                        };
                        f.destinations[d].hash = Some(digest);
                    }
                    (Some(d), Err(e)) => f.destinations[d].status = DestStatus::Failed(e),

                    (None, Ok((digest, _))) => {
                        if digest != expected {
                            // Never pick a "winning" read (plan §3.3).
                            f.source_error = Some(format!(
                                "source read is unstable: second read gave {}, copy stream gave {}. \
                                 Swap reader/cable/port and re-run.",
                                digest.hex(),
                                expected.hex()
                            ));
                        }
                        f.source_verify_hash = Some(digest);
                    }
                    (None, Err(e)) => f.source_error = Some(format!("source verify: {e}")),
                }
            }
        }

        // Report every failure found in this stage.
        for f in &files {
            for (d, df) in f.destinations.iter().enumerate() {
                if let DestStatus::Failed(reason) = &df.status {
                    if reason.starts_with("checksum mismatch") || reason.contains("verify") {
                        on_event(&Event::FileFailed {
                            path: f.path.clone(),
                            destination: Some(d),
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }

        // A file that mismatches on every destination points at the source
        // read or host RAM, not the drives (plan §5.3).
        for f in files.iter_mut() {
            let all_mismatch = n_dest > 1
                && f.destinations.iter().all(|d| {
                    matches!(&d.status, DestStatus::Failed(r) if r.starts_with("checksum mismatch"))
                });
            if all_mismatch && f.source_error.is_none() {
                f.source_error = Some(
                    "checksum mismatch on ALL destinations: suspect the source read or host RAM"
                        .into(),
                );
            }
            if let Some(e) = &f.source_error {
                if e.starts_with("source read is unstable")
                    || e.starts_with("source verify")
                    || e.starts_with("checksum mismatch on ALL")
                {
                    on_event(&Event::FileFailed {
                        path: f.path.clone(),
                        destination: None,
                        reason: e.clone(),
                    });
                }
            }
        }
    }

    let good = match spec.mode {
        VerifyMode::Inline => DestStatus::Copied,
        _ => DestStatus::Verified,
    };
    let all_good = files
        .iter()
        .all(|f| f.source_error.is_none() && f.destinations.iter().all(|d| d.status == good));
    let outcome = match (all_good, spec.mode) {
        (false, _) => Outcome::Failed,
        (true, VerifyMode::Inline) => Outcome::CopiedUnverified,
        (true, _) => Outcome::Verified,
    };

    let destinations = plan
        .roots
        .iter()
        .enumerate()
        .map(|(d, root)| DestinationResult {
            root: root.clone(),
            sync_method: copy.sync_methods[d],
            bytes_written: copy.bytes_written[d],
            verified_files: files
                .iter()
                .filter(|f| f.destinations[d].status == DestStatus::Verified)
                .count(),
            failed_files: files
                .iter()
                .filter(|f| matches!(f.destinations[d].status, DestStatus::Failed(_)))
                .count(),
        })
        .collect();

    Verified {
        files,
        destinations,
        outcome,
        cache_bypass: bypass,
        copy_time: copy.time,
        verify_time: if spec.mode == VerifyMode::Inline {
            Duration::ZERO
        } else {
            started.elapsed()
        },
    }
}
