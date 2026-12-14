//! Notices when one drive becomes very slow or stops responding.
//!
//! The job runs at the speed of its slowest drive, so the total speed can't
//! tell which one is to blame. Each drive has its own [`Meter`], which only
//! counts the time spent inside that drive's own reads, writes and flushes.
//! Waiting for another drive doesn't count.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// When a drive counts as too slow. The defaults stay quiet for a healthy
/// hard disk or an old USB 2 reader.
#[derive(Debug, Clone)]
pub struct SlowDrive {
    /// Judge the last stretch of this much busy time.
    pub window: Duration,
    /// Below this many bytes per second: always too slow.
    pub floor: f64,
    /// Too slow as well: `drop` times slower than earlier in the job, and
    /// below `ceiling` bytes per second.
    pub drop: f64,
    pub ceiling: f64,
    /// Smaller files aren't timed: opening, seeking and flushing take longer
    /// than moving their data.
    pub min_file: u64,
}

impl Default for SlowDrive {
    fn default() -> Self {
        SlowDrive {
            window: Duration::from_secs(15),
            floor: 5e6,
            drop: 8.0,
            ceiling: 40e6,
            min_file: 8 << 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Slow {
    pub bytes_per_sec: f64,
    /// Earlier in this stage, when enough was timed to say.
    pub usual: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Work {
    busy: Duration,
    bytes: u64,
}

impl Work {
    fn add(&mut self, o: Work) {
        self.busy += o.busy;
        self.bytes += o.bytes;
    }
    fn rate(&self) -> f64 {
        self.bytes as f64 / self.busy.as_secs_f64().max(1e-9)
    }
}

/// The file being moved now.
#[derive(Default)]
struct Current {
    chunks: VecDeque<Work>,
    total: Work,
}

#[derive(Clone, Copy)]
enum Op {
    Chunk,
    /// Writes may only reach the OS cache (Linux, Windows); the flush then
    /// does the real work, for the whole file.
    Flush,
}

#[derive(Default)]
struct State {
    cur: Option<Current>,
    op: Option<(Op, Instant)>,
    /// Since when a call to the drive has been running, whatever the file's
    /// size: a drive that stops answering on a small file, a flush, a
    /// rename or a create is named too.
    blocked: Option<Instant>,
    /// Finished files, newest last, as far back as the window reaches.
    recent: VecDeque<Work>,
    /// Every finished file.
    all: Work,
}

impl State {
    fn start(&mut self, op: Op, now: Instant) {
        self.blocked = Some(now);
        if self.cur.is_some() {
            self.op = Some((op, now));
        }
    }

    fn end(&mut self, bytes: u64, now: Instant, window: Duration) {
        self.blocked = None;
        let Some((_, since)) = self.op.take() else {
            return;
        };
        let Some(c) = &mut self.cur else { return };
        let w = Work {
            busy: now.saturating_duration_since(since),
            bytes,
        };
        c.total.add(w);
        c.chunks.push_back(w);
        trim(&mut c.chunks, window);
    }

    fn file_done(&mut self, ok: bool, window: Duration) {
        self.op = None;
        self.blocked = None;
        if let Some(c) = self.cur.take().filter(|_| ok) {
            self.all.add(c.total);
            self.recent.push_back(c.total);
            trim(&mut self.recent, window);
        }
    }

    fn check(&self, p: &SlowDrive, now: Instant) -> Option<Slow> {
        // Calls the rate below doesn't time (small files, create, rename):
        // named once one has run for a whole window. A timed call (a large
        // file's write or flush) is judged by its rate instead, so a long
        // but working flush isn't called a hang.
        if self.op.is_none()
            && self
                .blocked
                .is_some_and(|since| now.saturating_duration_since(since) >= p.window)
        {
            return Some(Slow {
                bytes_per_sec: 0.0,
                usual: None,
            });
        }
        let mut w = Work::default();
        if let Some(c) = &self.cur {
            if let Some((op, since)) = self.op {
                w.busy = now.saturating_duration_since(since);
                if matches!(op, Op::Flush) {
                    w.add(c.total);
                }
            }
            if !matches!(self.op, Some((Op::Flush, _))) {
                take(&mut w, &c.chunks, p.window);
            }
        }
        take(&mut w, &self.recent, p.window);
        if w.busy < p.window {
            return None;
        }
        let now = w.rate();
        let usual = (self.all.busy >= p.window / 5)
            .then(|| self.all.rate())
            .filter(|u| *u > now * 2.0);
        let dropped = now < p.ceiling && usual.is_some_and(|u| u > now * p.drop);
        (now < p.floor || dropped).then_some(Slow {
            bytes_per_sec: now,
            usual,
        })
    }
}

/// Adds the newest entries until `w` covers the window.
fn take(w: &mut Work, from: &VecDeque<Work>, window: Duration) {
    for x in from.iter().rev() {
        if w.busy >= window {
            return;
        }
        w.add(*x);
    }
}

/// Drops entries the window can no longer reach.
fn trim(v: &mut VecDeque<Work>, window: Duration) {
    let mut busy: Duration = v.iter().skip(1).map(|w| w.busy).sum();
    while v.len() > 1 && busy >= window {
        v.pop_front();
        busy -= v.front().map(|w| w.busy).unwrap_or_default();
    }
}

/// Times one drive's work in one stage. Shared between the thread doing the
/// work and the one reporting on it, so a call that hangs is noticed too.
pub(crate) struct Meter {
    policy: SlowDrive,
    st: Mutex<State>,
}

impl Meter {
    pub fn new(policy: SlowDrive) -> Meter {
        Meter {
            policy,
            st: Mutex::default(),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().expect("meter")
    }

    pub fn begin_file(&self, size: u64) {
        let mut st = self.st();
        st.op = None;
        st.cur = (size >= self.policy.min_file).then(Current::default);
    }

    /// Runs one read or write; `bytes` says how much it moved.
    pub fn chunk<T>(&self, f: impl FnOnce() -> T, bytes: impl FnOnce(&T) -> u64) -> T {
        self.op(Op::Chunk, f, bytes)
    }

    pub fn flush<T>(&self, f: impl FnOnce() -> T) -> T {
        self.op(Op::Flush, f, |_| 0)
    }

    fn op<T>(&self, op: Op, f: impl FnOnce() -> T, bytes: impl FnOnce(&T) -> u64) -> T {
        self.st().start(op, Instant::now());
        let r = f();
        self.st().end(bytes(&r), Instant::now(), self.policy.window);
        r
    }

    /// `ok`: the whole file was moved, so it says something about the
    /// drive's usual speed.
    /// Times a call that moves no data (create, rename): only to notice a
    /// drive that stops answering.
    pub fn call<T>(&self, f: impl FnOnce() -> T) -> T {
        self.st().blocked = Some(Instant::now());
        let r = f();
        self.st().blocked = None;
        r
    }

    pub fn end_file(&self, ok: bool) {
        self.st().file_done(ok, self.policy.window);
    }

    pub fn check(&self) -> Option<Slow> {
        self.st().check(&self.policy, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    /// A drive on a fake clock.
    struct Sim {
        st: State,
        p: SlowDrive,
        now: Instant,
    }

    impl Sim {
        fn new() -> Sim {
            Sim {
                st: State::default(),
                p: SlowDrive::default(),
                now: Instant::now(),
            }
        }
        fn op(&mut self, op: Op, bytes: u64, secs: f64) {
            self.st.start(op, self.now);
            self.now += Duration::from_secs_f64(secs);
            self.st.end(bytes, self.now, self.p.window);
        }
        fn open(&mut self) {
            self.st.cur = Some(Current::default());
        }
        /// One file in 8 MB pieces at `mbps`.
        fn file(&mut self, mb: u64, mbps: f64) -> Option<Slow> {
            self.open();
            let mut hit = None;
            for _ in 0..mb / 8 {
                self.op(Op::Chunk, 8 * MB, 8.0 / mbps);
                hit = hit.or(self.check());
            }
            self.op(Op::Flush, 0, 0.05);
            self.st.file_done(true, self.p.window);
            hit.or(self.check())
        }
        fn check(&self) -> Option<Slow> {
            self.st.check(&self.p, self.now)
        }
    }

    #[test]
    fn steady_drives_are_left_alone() {
        for mbps in [8.0, 30.0, 110.0, 2500.0] {
            let mut s = Sim::new();
            for _ in 0..20 {
                assert_eq!(s.file(2000, mbps), None, "{mbps} MB/s");
            }
        }
    }

    #[test]
    fn a_full_write_cache_on_a_fast_drive_is_normal() {
        let mut s = Sim::new();
        s.file(60_000, 3000.0);
        assert_eq!(s.file(60_000, 300.0), None);
        // A hard disk is half as fast on its inner tracks.
        let mut s = Sim::new();
        s.file(20_000, 200.0);
        assert_eq!(s.file(20_000, 80.0), None);
    }

    #[test]
    fn a_collapse_is_noticed_within_half_a_minute_with_both_speeds() {
        let mut s = Sim::new();
        assert_eq!(s.file(20_000, 360.0), None);
        let from = s.now;
        s.open();
        let hit = loop {
            s.op(Op::Chunk, 8 * MB, 8.0);
            if let Some(h) = s.check() {
                break h;
            }
        };
        assert!(s.now - from <= Duration::from_secs(30));
        assert!(hit.bytes_per_sec < 2e6, "{hit:?}");
        assert!((300e6..400e6).contains(&hit.usual.unwrap()), "{hit:?}");
    }

    #[test]
    fn slower_than_before_but_above_the_floor() {
        let mut s = Sim::new();
        s.file(20_000, 360.0);
        let hit = s.file(2000, 12.0).expect("30 times slower");
        assert!(hit.usual.is_some());
        // The same speed all along is just a slow drive.
        assert_eq!(Sim::new().file(2000, 12.0), None);
    }

    #[test]
    fn slow_from_the_start_has_no_usual_speed() {
        let hit = Sim::new().file(400, 1.0).unwrap();
        assert_eq!(hit.usual, None);
    }

    #[test]
    fn a_call_that_hangs_is_noticed_while_it_hangs() {
        let mut s = Sim::new();
        s.open();
        s.st.start(Op::Chunk, s.now);
        s.now += Duration::from_secs(14);
        assert_eq!(s.check(), None, "a hard disk spinning up");
        s.now += Duration::from_secs(2);
        assert_eq!(s.check().unwrap().bytes_per_sec, 0.0);
    }

    #[test]
    fn buffered_writes_count_with_their_flush() {
        // 4 GB into the cache in 2 s, then 20 s of flushing: 180 MB/s.
        let mut s = Sim::new();
        for _ in 0..3 {
            s.open();
            for _ in 0..500 {
                s.op(Op::Chunk, 8 * MB, 0.004);
            }
            s.st.start(Op::Flush, s.now);
            for _ in 0..20 {
                s.now += Duration::from_secs(1);
                assert_eq!(s.check(), None);
            }
            s.st.end(0, s.now, s.p.window);
            s.st.file_done(true, s.p.window);
            assert_eq!(s.check(), None);
        }
    }

    #[test]
    fn a_call_that_never_returns_is_named_on_small_files() {
        let mut s = Sim::new();
        // A small file: not timed by rate.
        s.st.cur = None;
        s.st.start(Op::Chunk, s.now);
        s.now += s.p.window - Duration::from_secs(1);
        assert_eq!(s.check(), None);
        s.now += Duration::from_secs(1);
        assert_eq!(s.check().map(|x| x.bytes_per_sec), Some(0.0));
        s.st.end(0, s.now, s.p.window);
        assert_eq!(s.check(), None);
    }

    #[test]
    fn small_files_are_not_timed() {
        let m = Meter::new(SlowDrive {
            window: Duration::ZERO,
            floor: f64::MAX,
            ..SlowDrive::default()
        });
        m.begin_file(1000);
        m.chunk(|| (), |_| 1000);
        m.end_file(true);
        assert_eq!(m.st().all.bytes, 0);
        m.begin_file(8 << 20);
        m.chunk(|| (), |_| 8 << 20);
        m.end_file(true);
        assert!(m.check().is_some());
    }
}
