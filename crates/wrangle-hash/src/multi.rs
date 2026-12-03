//! Hashing one byte stream with several algorithms at once.

use crate::{Digest, HashAlgo, Hasher};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

type Chunk = Arc<dyn AsRef<[u8]> + Send + Sync>;

enum Msg {
    Data(Chunk),
    /// Finish the current stream, send the digest back, start a new one.
    Finish,
}

/// Feeds one byte stream to several hash algorithms.
///
/// * [`MultiHasher::new`]: inline. Every `update` runs each algorithm in turn
///   on the caller's thread. Cheapest for one fast algorithm or small data.
/// * [`MultiHasher::threaded`]: one worker thread per algorithm, each behind
///   its own bounded queue of shared chunks. The stream is hashed by all
///   algorithms in parallel, so e.g. MD5 (~0.7 GB/s) does not hold xxh3
///   (~10+ GB/s) back on the same core; throughput is that of the slowest
///   algorithm, not the sum. When a queue is full, `update` blocks
///   (back-pressure), so memory stays bounded at `queue_depth` chunks per
///   algorithm.
///
/// [`MultiHasher::finish`] returns one [`Digest`] per algorithm, in the order
/// given at construction, and resets the hasher so the same instance (and its
/// threads) can hash the next file.
///
/// A panicking worker thread is re-raised on the caller's thread in
/// `finish`.
pub struct MultiHasher {
    algos: Vec<HashAlgo>,
    mode: Mode,
}

enum Mode {
    Inline(Vec<Hasher>),
    Threaded(Vec<Worker>),
}

struct Worker {
    tx: Option<SyncSender<Msg>>,
    result: Receiver<Digest>,
    handle: Option<JoinHandle<()>>,
}

impl MultiHasher {
    /// Inline (single-threaded) mode.
    pub fn new(algos: &[HashAlgo]) -> MultiHasher {
        MultiHasher {
            algos: algos.to_vec(),
            mode: Mode::Inline(algos.iter().map(|a| a.hasher()).collect()),
        }
    }

    /// One thread per algorithm, each with a queue of at most `queue_depth`
    /// chunks (minimum 1).
    pub fn threaded(algos: &[HashAlgo], queue_depth: usize) -> MultiHasher {
        let workers = algos
            .iter()
            .map(|&algo| {
                let (tx, rx) = sync_channel::<Msg>(queue_depth.max(1));
                let (res_tx, result) = sync_channel::<Digest>(1);
                let handle = std::thread::Builder::new()
                    .name(format!("wrangle-hash-{algo}"))
                    .spawn(move || worker(algo, rx, res_tx))
                    .expect("spawn hash worker thread");
                Worker {
                    tx: Some(tx),
                    result,
                    handle: Some(handle),
                }
            })
            .collect();
        MultiHasher {
            algos: algos.to_vec(),
            mode: Mode::Threaded(workers),
        }
    }

    pub fn algos(&self) -> &[HashAlgo] {
        &self.algos
    }

    pub fn is_threaded(&self) -> bool {
        matches!(self.mode, Mode::Threaded(_))
    }

    /// Hashes `data`. In threaded mode this copies `data` once into a shared
    /// buffer; use [`MultiHasher::update_shared`] to avoid the copy.
    pub fn update(&mut self, data: &[u8]) {
        match &mut self.mode {
            Mode::Inline(hs) => hs.iter_mut().for_each(|h| h.update(data)),
            Mode::Threaded(_) => self.update_shared(Arc::new(data.to_vec())),
        }
    }

    /// Hashes a chunk that is already shared (e.g. a pooled read buffer).
    /// In threaded mode every worker gets a clone of the `Arc`; the chunk is
    /// released once the slowest algorithm has hashed it.
    pub fn update_shared<C>(&mut self, chunk: Arc<C>)
    where
        C: AsRef<[u8]> + Send + Sync + 'static,
    {
        match &mut self.mode {
            Mode::Inline(hs) => {
                let data: &[u8] = (*chunk).as_ref();
                hs.iter_mut().for_each(|h| h.update(data));
            }
            Mode::Threaded(ws) => {
                let chunk: Chunk = chunk;
                for w in ws.iter() {
                    // A send error means the worker died; `finish` reports it.
                    if let Some(tx) = &w.tx {
                        let _ = tx.send(Msg::Data(chunk.clone()));
                    }
                }
            }
        }
    }

    /// Returns one digest per algorithm (construction order) and resets the
    /// hasher for the next stream.
    pub fn finish(&mut self) -> Vec<Digest> {
        match &mut self.mode {
            Mode::Inline(hs) => std::mem::take(hs)
                .into_iter()
                .zip(&self.algos)
                .map(|(h, a)| {
                    let d = h.finish();
                    hs.push(a.hasher());
                    d
                })
                .collect(),
            Mode::Threaded(ws) => {
                for w in ws.iter() {
                    if let Some(tx) = &w.tx {
                        let _ = tx.send(Msg::Finish);
                    }
                }
                ws.iter_mut()
                    .map(|w| match w.result.recv() {
                        Ok(d) => d,
                        Err(_) => w.propagate_panic(),
                    })
                    .collect()
            }
        }
    }
}

impl Worker {
    fn propagate_panic(&mut self) -> ! {
        self.tx = None;
        if let Some(h) = self.handle.take() {
            if let Err(payload) = h.join() {
                std::panic::resume_unwind(payload);
            }
        }
        panic!("hash worker thread exited unexpectedly");
    }
}

impl Drop for MultiHasher {
    fn drop(&mut self) {
        if let Mode::Threaded(ws) = &mut self.mode {
            // Closing the queues ends the workers.
            ws.iter_mut().for_each(|w| w.tx = None);
            for w in ws.iter_mut() {
                if let Some(h) = w.handle.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

fn worker(algo: HashAlgo, rx: Receiver<Msg>, results: SyncSender<Digest>) {
    let mut h = algo.hasher();
    for msg in rx {
        match msg {
            Msg::Data(chunk) => h.update((*chunk).as_ref()),
            Msg::Finish => {
                let done = std::mem::replace(&mut h, algo.hasher());
                if results.send(done.finish()).is_err() {
                    return;
                }
            }
        }
    }
}
