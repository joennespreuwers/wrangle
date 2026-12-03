//! The copy stage: read the source once, fan out to every destination and the
//! hasher (plan §3.2).
//!
//! ```text
//!            ┌─► hasher            (H_src)
//! reader ────┼─► dest 0 writer ─► temp ─► full flush ─► no-replace rename
//!            └─► dest N writer ─► …
//! ```
//!
//! The reader runs on the calling thread. Each consumer has a bounded
//! channel, so the reader runs at the speed of the slowest consumer and memory
//! is bounded by the buffer pool. A failing destination keeps draining its
//! channel, so it never stalls the others.

use crate::preflight::Plan;
use crate::scan::Scan;
use crate::{DestFile, DestStatus, Event, FileResult, JobSpec, Stage, Throttle};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::{BufPool, CacheBypass, DestWriter, PooledBuf, SyncMethod, UncachedReader};

const CHANNEL_DEPTH: usize = 4;

enum Msg {
    Begin(usize),
    Data(Arc<PooledBuf>),
    /// `true`: the source was read completely and did not change.
    End(bool),
}

enum WriteResult {
    Done(SyncMethod),
    Failed(String),
    /// The source failed; the partial temp file was removed.
    Aborted,
}

pub(crate) struct CopyOutput {
    pub files: Vec<FileResult>,
    pub sync_methods: Vec<Option<SyncMethod>>,
    pub bytes_written: Vec<u64>,
    pub source_bypass: Option<CacheBypass>,
    pub time: Duration,
}

pub(crate) fn copy(
    spec: &JobSpec,
    scan: &Scan,
    plan: &Plan,
    total: u64,
    on_event: &mut dyn FnMut(&Event),
) -> CopyOutput {
    let started = Instant::now();
    let n_dest = plan.roots.len();
    let mut files: Vec<FileResult> = scan
        .files
        .iter()
        .map(|f| FileResult {
            path: f.rel.to_string_lossy().into_owned(),
            size: f.size,
            source_hash: None,
            source_verify_hash: None,
            source_error: None,
            destinations: vec![
                DestFile {
                    status: DestStatus::Pending,
                    hash: None,
                };
                n_dest
            ],
        })
        .collect();

    // Create each destination root (fresh: preflight checked it doesn't
    // exist) and the full folder tree, including empty folders.
    let mut dest_ok = vec![true; n_dest];
    let mut dest_err: Vec<Option<String>> = vec![None; n_dest];
    for (i, root) in plan.roots.iter().enumerate() {
        let res = std::fs::create_dir(root).and_then(|_| {
            scan.dirs
                .iter()
                .try_for_each(|d| std::fs::create_dir_all(root.join(d)))
        });
        if let Err(e) = res {
            dest_ok[i] = false;
            dest_err[i] = Some(format!("cannot create folders: {e}"));
        }
    }

    let pool = BufPool::new(spec.buffers.max(CHANNEL_DEPTH + 2), spec.chunk_size);
    // Unbounded: one small message per file, and consumers must never block
    // on reporting a result while the reader is blocked on them.
    let (res_tx, res_rx) = unbounded::<(usize, usize, WriteResult)>();
    let (hash_tx, hash_rx) = unbounded::<(usize, Option<Digest>)>();

    let mut senders: Vec<Sender<Msg>> = Vec::new();
    let mut handles = Vec::new();

    for (i, root) in plan.roots.iter().enumerate() {
        let (tx, rx) = bounded::<Msg>(CHANNEL_DEPTH);
        senders.push(tx);
        let root = root.clone();
        let entries: Vec<(PathBuf, SystemTime)> = scan
            .files
            .iter()
            .map(|f| (f.rel.clone(), f.mtime))
            .collect();
        let res_tx = res_tx.clone();
        let broken = dest_err[i].clone();
        handles.push(
            std::thread::Builder::new()
                .name(format!("writer-{i}"))
                .spawn(move || writer(i, &root, &entries, broken, rx, res_tx))
                .expect("spawn writer"),
        );
    }
    drop(res_tx);

    let (htx, hrx) = bounded::<Msg>(CHANNEL_DEPTH);
    senders.push(htx);
    let algo = spec.algo;
    let hasher_handle = std::thread::Builder::new()
        .name("hasher".into())
        .spawn(move || hasher(algo, hrx, hash_tx))
        .expect("spawn hasher");

    // ---- reader (this thread) ----
    let mut done = 0u64;
    let mut throttle = Throttle::new();
    let mut source_bypass = None;
    let send_all = |m: &dyn Fn() -> Msg| {
        for s in &senders {
            // A consumer only disconnects if its thread panicked; the
            // join below surfaces that.
            let _ = s.send(m());
        }
    };

    for (idx, entry) in scan.files.iter().enumerate() {
        let path = spec.source.join(&entry.rel);
        let mut reader = match UncachedReader::open(&path) {
            Ok(r) => r,
            Err(e) => {
                fail_source(&mut files[idx], format!("cannot open: {e}"), on_event);
                continue;
            }
        };
        source_bypass.get_or_insert(reader.bypass());
        if reader.size() != entry.size {
            fail_source(
                &mut files[idx],
                "source changed since scan (size)".into(),
                on_event,
            );
            continue;
        }

        send_all(&|| Msg::Begin(idx));
        let mut ok = true;
        loop {
            let mut buf = pool.take();
            match reader.read_chunk(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    done += n as u64;
                    let shared = Arc::new(buf);
                    send_all(&|| Msg::Data(Arc::clone(&shared)));
                    if throttle.ready() {
                        on_event(&Event::Progress {
                            stage: Stage::Copy,
                            done_bytes: done,
                            total_bytes: total,
                        });
                    }
                }
                Err(e) => {
                    // Phase 0: no read retries yet (plan §5.2 asks for 3).
                    fail_source(&mut files[idx], format!("read error: {e}"), on_event);
                    ok = false;
                    break;
                }
            }
        }
        if ok && !unchanged(&path, entry.size, entry.mtime) {
            fail_source(
                &mut files[idx],
                "source modified during copy".into(),
                on_event,
            );
            ok = false;
        }
        send_all(&|| Msg::End(ok));
    }
    drop(senders);

    for h in handles {
        h.join().expect("writer thread panicked");
    }
    hasher_handle.join().expect("hasher thread panicked");
    let writes: Vec<_> = res_rx.iter().collect();
    let hashes: Vec<_> = hash_rx.iter().collect();

    for (idx, digest) in hashes {
        files[idx].source_hash = digest;
    }

    let mut sync_methods = vec![None; n_dest];
    for (idx, d, r) in writes {
        match r {
            WriteResult::Done(m) => {
                sync_methods[d].get_or_insert(m);
                files[idx].destinations[d].status = DestStatus::Copied;
            }
            WriteResult::Failed(reason) => {
                on_event(&Event::FileFailed {
                    path: files[idx].path.clone(),
                    destination: Some(d),
                    reason: reason.clone(),
                });
                files[idx].destinations[d].status = DestStatus::Failed(reason);
            }
            WriteResult::Aborted => {}
        }
    }

    // Make the renames durable: flush every folder we wrote into, once.
    for (d, root) in plan.roots.iter().enumerate() {
        let dirs: BTreeSet<PathBuf> = std::iter::once(root.clone())
            .chain(scan.dirs.iter().map(|x| root.join(x)))
            .collect();
        for dir in dirs.iter().rev() {
            if let Err(e) = wrangle_io::sync_dir(dir) {
                for f in files.iter_mut() {
                    let st = &mut f.destinations[d].status;
                    if *st == DestStatus::Copied {
                        *st = DestStatus::Failed(format!(
                            "cannot flush folder {}: {e}",
                            dir.display()
                        ));
                    }
                }
                break;
            }
        }
        if let Some(parent) = root.parent() {
            let _ = wrangle_io::sync_dir(parent);
        }
    }

    let bytes_written = (0..n_dest)
        .map(|d| {
            files
                .iter()
                .filter(|f| f.destinations[d].status == DestStatus::Copied)
                .map(|f| f.size)
                .sum()
        })
        .collect();

    on_event(&Event::Progress {
        stage: Stage::Copy,
        done_bytes: done,
        total_bytes: total,
    });

    CopyOutput {
        files,
        sync_methods,
        bytes_written,
        source_bypass,
        time: started.elapsed(),
    }
}

fn fail_source(f: &mut FileResult, reason: String, on_event: &mut dyn FnMut(&Event)) {
    on_event(&Event::FileFailed {
        path: f.path.clone(),
        destination: None,
        reason: reason.clone(),
    });
    f.source_error = Some(reason);
}

fn unchanged(path: &Path, size: u64, mtime: SystemTime) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.len() == size && m.modified().ok() == Some(mtime),
        Err(_) => false,
    }
}

fn hasher(algo: HashAlgo, rx: Receiver<Msg>, out: Sender<(usize, Option<Digest>)>) {
    let mut cur: Option<(usize, wrangle_hash::Hasher)> = None;
    for m in rx {
        match m {
            Msg::Begin(i) => cur = Some((i, algo.hasher())),
            Msg::Data(b) => {
                if let Some((_, h)) = cur.as_mut() {
                    h.update(&b);
                }
            }
            Msg::End(ok) => {
                if let Some((i, h)) = cur.take() {
                    let _ = out.send((i, ok.then(|| h.finish())));
                }
            }
        }
    }
}

fn temp_name(final_path: &Path) -> PathBuf {
    let name = final_path.file_name().unwrap_or_default().to_string_lossy();
    final_path.with_file_name(format!(".{name}.wrangle-part"))
}

struct Current {
    idx: usize,
    writer: Option<DestWriter>,
    temp: PathBuf,
    error: Option<String>,
}

fn writer(
    d: usize,
    root: &Path,
    entries: &[(PathBuf, SystemTime)],
    broken: Option<String>,
    rx: Receiver<Msg>,
    out: Sender<(usize, usize, WriteResult)>,
) {
    let mut cur: Option<Current> = None;
    for m in rx {
        match m {
            Msg::Begin(idx) => {
                let final_path = root.join(&entries[idx].0);
                let temp = temp_name(&final_path);
                let (writer, error) = match &broken {
                    Some(e) => (None, Some(e.clone())),
                    None => match DestWriter::create_new(&temp) {
                        Ok(w) => (Some(w), None),
                        Err(e) => (None, Some(format!("cannot create {}: {e}", temp.display()))),
                    },
                };
                cur = Some(Current {
                    idx,
                    writer,
                    temp,
                    error,
                });
            }
            Msg::Data(buf) => {
                if let Some(c) = cur.as_mut() {
                    if let Some(w) = c.writer.as_mut() {
                        if let Err(e) = w.write_all(&buf) {
                            c.error = Some(format!("write error: {e}"));
                            c.writer = None;
                            let _ = std::fs::remove_file(&c.temp);
                        }
                    }
                }
            }
            Msg::End(source_ok) => {
                let Some(c) = cur.take() else { continue };
                let created = c.writer.is_some();
                let result = if !source_ok {
                    WriteResult::Aborted
                } else if let Some(e) = c.error {
                    WriteResult::Failed(e)
                } else {
                    let w = c.writer.expect("writer present without error");
                    let final_path = root.join(&entries[c.idx].0);
                    match finish(w, &c.temp, &final_path, entries[c.idx].1) {
                        Ok(m) => WriteResult::Done(m),
                        Err(e) => WriteResult::Failed(e),
                    }
                };
                if !matches!(result, WriteResult::Done(_)) && created {
                    // Only remove a temp file this writer created.
                    let _ = std::fs::remove_file(&c.temp);
                }
                let _ = out.send((c.idx, d, result));
            }
        }
    }
}

fn finish(
    w: DestWriter,
    temp: &Path,
    final_path: &Path,
    mtime: SystemTime,
) -> Result<SyncMethod, String> {
    // mtime is set before the flush so it is part of what gets flushed.
    // Some filesystems can't store it exactly (FAT: 2 s); never used for
    // verification (plan §5.3).
    let _ = w.file().set_modified(mtime);
    let method = w.finish().map_err(|e| format!("flush failed: {e}"))?;
    wrangle_io::rename_noreplace(temp, final_path)
        .map_err(|e| format!("cannot rename into place {}: {e}", final_path.display()))?;
    Ok(method)
}
