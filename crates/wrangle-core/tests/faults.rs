//! Release gate (plan §8.1): an in-process fault-injecting volume and one
//! scenario per §5 failure case.
//!
//! The one invariant every scenario checks, whatever the fault: **Wrangle
//! never claims "verified" or "SAFE TO FORMAT" for bytes that are not the
//! source's.** Concretely, after every run:
//!
//! - every destination file reported `Verified` is byte-identical to the
//!   source file on disk;
//! - `Outcome::Verified` means every file is verified on every destination;
//! - SAFE TO FORMAT implies `Outcome::Verified` and enough real copies;
//! - an MHL is only written to a destination whose every file verified, and
//!   that MHL re-verifies cleanly from disk;
//! - a finished (not paused) job leaves no `.wrangle-part` temp files.
//!
//! On top of that each scenario checks its own §5 behaviour (retry, re-copy,
//! partial, pause/resume, the reported reason). A seeded random sweep at the
//! end throws mixed faults at the engine and checks the invariant alone.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::{
    verify_folder, DestStatus, DestinationState, Event, JobReport, JobSpec, Outcome, RunOptions,
    SlowDrive, VerifyMode, Warning,
};
use wrangle_hash::HashAlgo;
use wrangle_io::{AlignedBuf, CacheBypass, DeviceSet, PhysicalDevice, SyncMethod};
use wrangle_mhl::{CreatorInfo, HashAction, HashList, HashValue, History, MediaHash, ProcessType};

// ---------------------------------------------------------------------------
// Fixture: a card "A002" and two destination drives "SSD_1", "SSD_2".
// ---------------------------------------------------------------------------

const SRC: &str = "A002";
const D1: &str = "SSD_1";
const D2: &str = "SSD_2";
/// The clip most scenarios aim at; 400 kB, so several 64 KiB chunks.
const TARGET: &str = "A002C002.MOV";
const CLIPS: [&str; 4] = [
    "CLIPS/A002C000.MOV",
    "CLIPS/A002C001.MOV",
    "CLIPS/A002C002.MOV",
    "CLIPS/A002C003.MOV",
];

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    src: PathBuf,
    j: PathBuf,
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 37 + seed as usize * 11) % 249) as u8)
        .collect()
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join(SRC);
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    for (i, c) in CLIPS.iter().enumerate() {
        fs::write(src.join(c), pattern(250_000 + i * 50_000, i as u8)).unwrap();
    }
    fs::write(src.join("A002.XML"), b"<clip/>").unwrap();
    fs::write(src.join("EMPTY.BIN"), b"").unwrap();
    fs::write(src.join(".DS_Store"), b"junk").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("CLIPS/A002C000.MOV", src.join("LINK.MOV")).unwrap();
    fs::create_dir(base.join(D1)).unwrap();
    fs::create_dir(base.join(D2)).unwrap();
    Fixture {
        j: base.join("journal/wrangle.db"),
        _dir: dir,
        base,
        src,
    }
}

impl Fixture {
    fn spec(&self, mode: VerifyMode) -> JobSpec {
        let mut s = JobSpec::new(&self.src, vec![self.base.join(D1), self.base.join(D2)]);
        s.mode = mode;
        s.chunk_size = 64 << 10;
        s.buffers = 6;
        s
    }
    fn journal(&self) -> Journal {
        Journal::open(&self.j).unwrap()
    }
}

// ---------------------------------------------------------------------------
// The fault-injecting volume.
// ---------------------------------------------------------------------------

/// A fault on one file's I/O stream. Offsets are within the file.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Flip a bit of the byte at `at` as it is read.
    FlipRead(u64),
    /// Flip a bit of the byte at `at` as it is written.
    FlipWrite(u64),
    /// Hand out reads in pieces of at most `n` bytes (legal, valid data).
    ShortReads(usize),
    /// Report end-of-file at `at` (a lying reader: silently short).
    TruncateRead(u64),
    /// Silently drop every byte from `at` on while reporting success (a
    /// lying drive or controller).
    DropWrite(u64),
    /// EIO when the read reaches `at`.
    EioRead(u64),
    /// EIO when the write reaches `at`.
    EioWrite(u64),
    /// Rewrite the source file (same size, new mtime) as it is opened: a
    /// recorder still writing.
    ModifyAfterOpen,
}

impl Fault {
    fn on_read(self) -> bool {
        matches!(
            self,
            Fault::FlipRead(_)
                | Fault::ShortReads(_)
                | Fault::TruncateRead(_)
                | Fault::EioRead(_)
                | Fault::ModifyAfterOpen
        )
    }
}

/// A fault on the files of one device whose name ends with `file`.
struct Rule {
    device: &'static str,
    file: &'static str,
    fault: Fault,
    /// Leave the first `skip` matching opens alone.
    skip: u32,
    /// Then apply to `n` opens (`None`: every later open).
    opens: Option<u32>,
    seen: AtomicU32,
}

fn rule(device: &'static str, file: &'static str, fault: Fault, opens: Option<u32>) -> Rule {
    Rule {
        device,
        file,
        fault,
        skip: 0,
        opens,
        seen: AtomicU32::new(0),
    }
}

/// Device-wide state: bytes moved, and faults that hit the whole device.
#[derive(Default)]
struct Device {
    /// Bytes read + written through this device so far.
    bytes: AtomicU64,
    /// Disk full once this many bytes have been written in total.
    full_at: Mutex<Option<u64>>,
    /// Device disappears once this many bytes have moved.
    vanish_at: Mutex<Option<u64>>,
    /// Every transfer takes this long once so many bytes have moved.
    slow: Mutex<Option<(u64, Duration)>>,
    full: AtomicBool,
    vanished: AtomicBool,
}

impl Device {
    /// Accounts `n` bytes; returns the error the device raises, if any.
    fn transfer(&self, n: usize, writing: bool) -> io::Result<()> {
        if self.vanished.load(Ordering::SeqCst) {
            return Err(gone());
        }
        let before = self.bytes.load(Ordering::SeqCst);
        let after = before + n as u64;
        if let Some(at) = *self.vanish_at.lock().unwrap() {
            if after > at {
                self.vanished.store(true, Ordering::SeqCst);
                return Err(gone());
            }
        }
        if writing {
            if self.full.load(Ordering::SeqCst) {
                return Err(full());
            }
            if let Some(at) = *self.full_at.lock().unwrap() {
                if after > at {
                    self.full.store(true, Ordering::SeqCst);
                    return Err(full());
                }
            }
        }
        self.bytes.store(after, Ordering::SeqCst);
        let slow = *self.slow.lock().unwrap();
        if let Some((_, delay)) = slow.filter(|(at, _)| after > *at) {
            std::thread::sleep(delay);
        }
        Ok(())
    }
    fn check(&self) -> io::Result<()> {
        if self.vanished.load(Ordering::SeqCst) {
            Err(gone())
        } else {
            Ok(())
        }
    }
    /// "Plug back in" / "free some space".
    fn heal(&self) {
        *self.vanish_at.lock().unwrap() = None;
        *self.full_at.lock().unwrap() = None;
        self.vanished.store(false, Ordering::SeqCst);
        self.full.store(false, Ordering::SeqCst);
    }
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "injected: device not configured")
}
fn full() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "injected: no space left on device",
    )
}
fn eio() -> io::Error {
    io::Error::other("injected: input/output error")
}

/// Real files underneath; every top-level folder of the fixture is its own
/// physical device; faults injected per [`Rule`] and per [`Device`].
struct FaultIo {
    base: PathBuf,
    rules: Vec<Rule>,
    devices: Mutex<HashMap<String, Arc<Device>>>,
    fired: AtomicU32,
}

impl FaultIo {
    fn new(base: &Path, rules: Vec<Rule>) -> Arc<FaultIo> {
        Arc::new(FaultIo {
            base: base.to_path_buf(),
            rules,
            devices: Mutex::new(HashMap::new()),
            fired: AtomicU32::new(0),
        })
    }
    fn device_name(&self, p: &Path) -> String {
        p.strip_prefix(&self.base)
            .ok()
            .and_then(|r| r.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn device(&self, name: &str) -> Arc<Device> {
        Arc::clone(self.devices.lock().unwrap().entry(name.into()).or_default())
    }
    fn dev_of(&self, p: &Path) -> Arc<Device> {
        self.device(&self.device_name(p))
    }
    fn full_at(self: &Arc<Self>, dev: &str, at: u64) -> Arc<Self> {
        *self.device(dev).full_at.lock().unwrap() = Some(at);
        Arc::clone(self)
    }
    fn vanish_at(self: &Arc<Self>, dev: &str, at: u64) -> Arc<Self> {
        *self.device(dev).vanish_at.lock().unwrap() = Some(at);
        Arc::clone(self)
    }
    fn slow_at(self: &Arc<Self>, dev: &str, at: u64, delay: Duration) -> Arc<Self> {
        *self.device(dev).slow.lock().unwrap() = Some((at, delay));
        Arc::clone(self)
    }
    /// The faults that apply to this open of `p`.
    fn faults_for(&self, p: &Path, reading: bool) -> Vec<Fault> {
        let dev = self.device_name(p);
        let name = p.to_string_lossy();
        self.rules
            .iter()
            .filter(|r| {
                if r.device != dev || !name.contains(r.file) || r.fault.on_read() != reading {
                    return false;
                }
                let k = r.seen.fetch_add(1, Ordering::SeqCst);
                k >= r.skip && r.opens.is_none_or(|n| k < r.skip + n)
            })
            .map(|r| r.fault)
            .collect()
    }
}

impl Io for FaultIo {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>> {
        let dev = self.dev_of(path);
        dev.check()?;
        let faults = self.faults_for(path, true);
        // Rewritten just before the open (Windows refuses writes to a file
        // another handle holds); the engine sees the same thing: content and
        // mtime differ from the scan.
        if faults.iter().any(|f| matches!(f, Fault::ModifyAfterOpen)) {
            let mut b = fs::read(path)?;
            b[0] ^= 0xff;
            let fh = fs::OpenOptions::new().write(true).open(path)?;
            io::Write::write_all(&mut &fh, &b)?;
            fh.set_modified(SystemTime::now() + Duration::from_secs(10))?;
            self.fired.fetch_add(1, Ordering::SeqCst);
        }
        let inner = RealIo.open_read(path)?;
        Ok(Box::new(FaultRead {
            inner,
            dev,
            faults,
            pos: 0,
            pending: Vec::new(),
            ended: false,
        }))
    }
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>> {
        let dev = self.dev_of(path);
        dev.check()?;
        Ok(Box::new(FaultWrite {
            inner: RealIo.create_new(path)?,
            dev,
            faults: self.faults_for(path, false),
            pos: 0,
        }))
    }
    fn rename_noreplace(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.dev_of(b).check()?;
        RealIo.rename_noreplace(a, b)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        self.dev_of(d).check()?;
        RealIo.sync_dir(d)
    }
    fn devices(&self, p: &Path) -> io::Result<DeviceSet> {
        let p = fs::canonicalize(p)?;
        let id = self.device_name(&p);
        Ok([PhysicalDevice::Disk {
            id: format!("serial:{id}"),
            bsd_or_kernel_name: id,
            rotational: None,
            removable: None,
        }]
        .into_iter()
        .collect())
    }
    fn is_present(&self, dir: &Path) -> bool {
        self.dev_of(dir).check().is_ok() && dir.is_dir()
    }
}

struct FaultRead {
    inner: Box<dyn ReadFile>,
    dev: Arc<Device>,
    faults: Vec<Fault>,
    pos: u64,
    /// Bytes read from the real file but not handed out yet (short reads).
    pending: Vec<u8>,
    ended: bool,
}

impl ReadFile for FaultRead {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn bypass(&self) -> CacheBypass {
        self.inner.bypass()
    }
    fn read_chunk(&mut self, buf: &mut AlignedBuf) -> io::Result<usize> {
        self.dev.check()?;
        if self.ended {
            buf.set_len(0);
            return Ok(0);
        }
        if self.pending.is_empty() {
            let n = self.inner.read_chunk(buf)?;
            if n == 0 {
                return Ok(0);
            }
            self.pending = buf[..n].to_vec();
        }
        let start = self.pos;
        let mut take = self.pending.len();
        for f in &self.faults {
            if let Fault::ShortReads(max) = *f {
                take = take.min(max);
            }
        }
        let end = start + take as u64;
        for f in &self.faults {
            match *f {
                Fault::EioRead(at) if (start..end).contains(&at) => {
                    self.pending.clear();
                    return Err(eio());
                }
                Fault::TruncateRead(at) if at < end => {
                    take = at.saturating_sub(start) as usize;
                    self.ended = true;
                }
                _ => {}
            }
        }
        self.dev.transfer(take, false)?;
        buf.spare_mut()[..take].copy_from_slice(&self.pending[..take]);
        buf.set_len(take);
        self.pending.drain(..take);
        for f in &self.faults {
            if let Fault::FlipRead(at) = *f {
                if (start..start + take as u64).contains(&at) {
                    buf[(at - start) as usize] ^= 0x10;
                }
            }
        }
        self.pos += take as u64;
        Ok(take)
    }
}

struct FaultWrite {
    inner: Box<dyn WriteFile>,
    dev: Arc<Device>,
    faults: Vec<Fault>,
    pos: u64,
}

impl WriteFile for FaultWrite {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let start = self.pos;
        let end = start + data.len() as u64;
        let mut out = data.to_vec();
        for f in &self.faults {
            match *f {
                Fault::EioWrite(at) if (start..end).contains(&at) => return Err(eio()),
                Fault::FlipWrite(at) if (start..end).contains(&at) => {
                    out[(at - start) as usize] ^= 0x01;
                }
                Fault::DropWrite(at) if at < end => {
                    out.truncate(at.saturating_sub(start) as usize);
                }
                _ => {}
            }
        }
        self.dev.transfer(data.len(), true)?;
        self.inner.write_all(&out)?;
        self.pos = end;
        Ok(())
    }
    fn set_modified(&mut self, t: SystemTime) -> io::Result<()> {
        self.dev.check()?;
        self.inner.set_modified(t)
    }
    fn finish(self: Box<Self>) -> io::Result<SyncMethod> {
        self.dev.check()?;
        self.inner.finish()
    }
}

// ---------------------------------------------------------------------------
// Running and the invariant.
// ---------------------------------------------------------------------------

struct Run {
    report: JobReport,
    events: Vec<Event>,
}

impl Run {
    fn retries(&self, dest: Option<usize>) -> usize {
        self.events
            .iter()
            .filter(|e| matches!(e, Event::Retry { destination, .. } if *destination == dest))
            .count()
    }
    fn file(&self, suffix: &str) -> &wrangle_core::FileResult {
        self.report
            .files
            .iter()
            .find(|f| f.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("{suffix} not in report"))
    }
}

fn opts(io: &Arc<FaultIo>) -> RunOptions {
    RunOptions {
        io: Arc::clone(io) as Arc<dyn Io>,
        retry_backoff: Duration::from_millis(1),
        ..RunOptions::default()
    }
}

fn start(f: &Fixture, s: &JobSpec, io: &Arc<FaultIo>) -> Run {
    let mut events = Vec::new();
    let report = wrangle_core::start(s, &mut f.journal(), &opts(io), &mut |e| {
        events.push(e.clone())
    })
    .expect("job runs");
    let r = Run { report, events };
    assert_invariant(f, &r.report);
    r
}

fn resume(f: &Fixture, job: &str, io: &Arc<FaultIo>) -> Run {
    let mut events = Vec::new();
    let report = wrangle_core::resume(job, &mut f.journal(), &opts(io), &mut |e| {
        events.push(e.clone())
    })
    .expect("resume runs");
    let r = Run { report, events };
    assert_invariant(f, &r.report);
    r
}

/// The release-gate invariant: no false "verified", no false "safe".
fn assert_invariant(f: &Fixture, r: &JobReport) {
    let ctx = || format!("{:#?}\n{:#?}", r.destinations, r.files);
    for file in &r.files {
        let source = fs::read(f.src.join(&file.path)).unwrap();
        for (d, df) in file.destinations.iter().enumerate() {
            if df.status == DestStatus::Verified {
                let copy = fs::read(r.destinations[d].root.join(&file.path)).unwrap_or_default();
                assert!(
                    copy == source,
                    "FALSE VERIFIED: {} on destination {d} differs from the source\n{}",
                    file.path,
                    ctx()
                );
            }
        }
    }
    if r.outcome == Outcome::Verified {
        assert!(r.reason.is_none(), "{:?}", r.reason);
        for file in &r.files {
            assert!(file.source_error.is_none(), "{}", ctx());
            assert!(
                file.destinations
                    .iter()
                    .all(|d| d.status == DestStatus::Verified),
                "verified job with an unverified copy\n{}",
                ctx()
            );
        }
        assert!(r
            .destinations
            .iter()
            .all(|d| d.state == DestinationState::Active && d.failed_files == 0));
    }
    let s = &r.safe_to_format;
    if s.safe {
        assert_eq!(r.outcome, Outcome::Verified, "FALSE SAFE\n{}", ctx());
        assert!(s.counted_copies >= s.required && s.reasons.is_empty());
    } else {
        assert!(!s.reasons.is_empty(), "NOT SAFE needs a reason");
    }
    for (d, dest) in r.destinations.iter().enumerate() {
        if !dest.mhl.is_empty() {
            assert!(
                r.files
                    .iter()
                    .all(|x| x.destinations[d].status == DestStatus::Verified),
                "MHL written to destination {d} with unverified files\n{}",
                ctx()
            );
            let root = dest.root.clone();
            let v = verify_folder(&root, |_| {}).unwrap();
            assert!(
                v.missing.is_empty()
                    && v.hash_mismatches.is_empty()
                    && v.size_mismatches.is_empty()
                    && v.read_errors.is_empty()
                    && v.chain_issues.is_empty(),
                "MHL on destination {d} does not re-verify: {v:#?}"
            );
        }
        if !matches!(r.outcome, Outcome::Paused | Outcome::Cancelled) && dest.root.is_dir() {
            for e in walk(&dest.root) {
                assert!(
                    !e.to_string_lossy().ends_with(".wrangle-part"),
                    "temp file left behind: {}",
                    e.display()
                );
            }
        }
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn assert_not_safe(r: &Run) {
    assert!(!r.report.safe_to_format.safe);
    assert_ne!(r.report.outcome, Outcome::Verified);
}

fn assert_others_verified(r: &Run, except: &str) {
    for file in r.report.files.iter().filter(|f| !f.path.ends_with(except)) {
        assert!(
            file.destinations
                .iter()
                .all(|d| d.status == DestStatus::Verified),
            "{} should still verify: {:?}",
            file.path,
            file.destinations
        );
    }
}

fn dest_error(r: &Run, suffix: &str, d: usize) -> String {
    match &r.file(suffix).destinations[d].status {
        DestStatus::Failed(e) => e.clone(),
        other => panic!("expected destination {d} failed, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Baseline.
// ---------------------------------------------------------------------------

#[test]
fn clean_run_is_verified_and_safe_on_two_drives() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![]);
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Verified);
    assert!(
        r.report.safe_to_format.safe,
        "{:?}",
        r.report.safe_to_format
    );
    // §5.2: zero-byte files are copied and flagged; OS junk is ignored and
    // listed; symlinks are not followed but listed.
    assert!(r.file("EMPTY.BIN").destinations[0].status == DestStatus::Verified);
    assert!(r
        .report
        .warnings
        .iter()
        .any(|w| matches!(w, Warning::ZeroByteFiles { count: 1 })));
    assert_eq!(r.report.ignored, vec![".DS_Store".to_string()]);
    #[cfg(unix)]
    {
        assert_eq!(r.report.symlinks, vec!["LINK.MOV".to_string()]);
        assert!(!f.base.join(D1).join("A002/LINK.MOV").exists());
    }
}

#[test]
fn legal_short_reads_still_verify() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![
            rule(SRC, ".MOV", Fault::ShortReads(4096), None),
            rule(D1, ".MOV", Fault::ShortReads(12_288), None),
        ],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Verified);
}

// ---------------------------------------------------------------------------
// §5.2 Source problems.
// ---------------------------------------------------------------------------

#[test]
fn source_eio_is_retried_then_succeeds() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(SRC, TARGET, Fault::EioRead(100_000), Some(2))],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Verified);
    assert_eq!(r.retries(None), 2);
}

#[test]
fn persistent_source_eio_fails_only_that_file() {
    for mode in [VerifyMode::SourceDest, VerifyMode::Dest, VerifyMode::Inline] {
        let f = fixture();
        let io = FaultIo::new(
            &f.base,
            vec![rule(SRC, TARGET, Fault::EioRead(100_000), None)],
        );
        let r = start(&f, &f.spec(mode), &io);
        assert_eq!(r.report.outcome, Outcome::Failed, "{mode:?}");
        assert_not_safe(&r);
        let err = r.file(TARGET).source_error.clone().unwrap();
        assert!(err.contains("read error after 3 attempts"), "{err}");
        if mode != VerifyMode::Inline {
            assert_others_verified(&r, TARGET);
        }
    }
}

#[test]
fn eio_on_the_source_verify_read_fails_the_file() {
    // The copy read is fine; every independent second read fails.
    let f = fixture();
    let mut r0 = rule(SRC, TARGET, Fault::EioRead(5), None);
    r0.skip = 1;
    let io = FaultIo::new(&f.base, vec![r0]);
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    let err = r.file(TARGET).source_error.clone().unwrap();
    assert!(err.contains("source verify read failed"), "{err}");
    assert_others_verified(&r, TARGET);
}

#[test]
fn unstable_source_read_is_never_verified() {
    // One bad read during the copy: every destination receives the same
    // wrong bytes, so readback alone agrees with them. Only the independent
    // second source read can tell (plan §3.3).
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(SRC, TARGET, Fault::FlipRead(123_457), Some(1))],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    let err = r.file(TARGET).source_error.clone().unwrap();
    assert!(err.starts_with("source read is unstable"), "{err}");
}

#[test]
fn lying_end_of_file_on_the_source_is_never_verified() {
    // The reader reports EOF 100 kB early. The copies and the copy hash
    // agree with each other, so this must be caught by size, in every mode.
    for mode in [VerifyMode::SourceDest, VerifyMode::Dest] {
        let f = fixture();
        let io = FaultIo::new(
            &f.base,
            vec![rule(SRC, TARGET, Fault::TruncateRead(200_000), None)],
        );
        let r = start(&f, &f.spec(mode), &io);
        assert_eq!(r.report.outcome, Outcome::Failed, "{mode:?}");
        assert_not_safe(&r);
        assert!(r.file(TARGET).source_error.is_some(), "{mode:?}");
        assert_others_verified(&r, TARGET);
    }
}

#[test]
fn lying_end_of_file_once_is_retried() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(SRC, TARGET, Fault::TruncateRead(200_000), Some(1))],
    );
    let r = start(&f, &f.spec(VerifyMode::Dest), &io);
    assert_eq!(r.report.outcome, Outcome::Verified);
    assert_eq!(r.retries(None), 1);
}

#[test]
fn source_modified_during_copy_fails_the_file() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(SRC, TARGET, Fault::ModifyAfterOpen, Some(1))],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(io.fired.load(Ordering::SeqCst), 1);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    assert_eq!(
        r.file(TARGET).source_error.as_deref(),
        Some("source modified during copy")
    );
    assert_others_verified(&r, TARGET);
}

#[test]
fn card_pulled_mid_copy_pauses_and_resumes_on_reinsert() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![]).vanish_at(SRC, 500_000);
    let r1 = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r1.report.outcome, Outcome::Paused);
    assert!(r1.report.reason.as_deref().unwrap().contains("disappeared"));
    assert_not_safe(&r1);

    io.device(SRC).heal();
    let r2 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r2.report.outcome, Outcome::Verified);
    assert!(r2.report.safe_to_format.safe);
}

#[test]
fn card_pulled_during_source_verify_pauses_and_resumes() {
    let f = fixture();
    let total: u64 = (0..4).map(|i| 250_000 + i * 50_000).sum::<u64>() + 7;
    // The copy reads `total` bytes; vanish half-way through the second read.
    let io = FaultIo::new(&f.base, vec![]).vanish_at(SRC, total + total / 2);
    let r1 = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r1.report.outcome, Outcome::Paused, "{:?}", r1.report.reason);
    assert_not_safe(&r1);

    io.device(SRC).heal();
    let r2 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r2.report.outcome, Outcome::Verified);
}

#[test]
fn source_mhl_mismatch_is_a_hard_stop_even_for_a_consistent_bad_reader() {
    // A reader that flips the same bit on EVERY read: copy and second read
    // agree, so without a reference nothing can catch it. A source MHL is
    // that reference (plan §3.8, §5.2).
    let f = fixture();
    seal_source(&f.src);
    let io = FaultIo::new(
        &f.base,
        vec![rule(SRC, TARGET, Fault::FlipRead(300_001), None)],
    );
    let mut s = f.spec(VerifyMode::SourceDest);
    s.algos = vec![HashAlgo::Xxh64];
    let r = start(&f, &s, &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    let err = r.file(TARGET).source_error.clone().unwrap();
    assert!(err.contains("MHL"), "{err}");
}

fn seal_source(src: &Path) {
    let mut h = History::open(src).unwrap();
    let mut list = HashList::new(CreatorInfo::wrangle("test-camera"), ProcessType::InPlace);
    for c in CLIPS {
        let p = src.join(c);
        let hex = HashAlgo::Md5.digest(&fs::read(&p).unwrap()).to_mhl_string();
        list.hashes.push(
            MediaHash::file(
                c,
                fs::metadata(&p).unwrap().len(),
                None,
                vec![HashValue::new("md5", hex).with_action(HashAction::Original)],
            )
            .unwrap(),
        );
    }
    h.write_generation(list).unwrap();
}

// ---------------------------------------------------------------------------
// §5.3 Destination problems.
// ---------------------------------------------------------------------------

#[test]
fn bit_flip_on_write_is_recopied_once_then_verifies() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(D2, TARGET, Fault::FlipWrite(77_777), Some(1))],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Verified);
    assert_eq!(r.retries(Some(1)), 1);
    assert!(r.report.safe_to_format.safe);
}

#[test]
fn repeated_bit_flips_on_write_suspect_the_destination_hardware() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![rule(D2, TARGET, Fault::FlipWrite(77_777), None)],
    );
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    let err = dest_error(&r, TARGET, 1);
    assert!(err.contains("suspect the destination"), "{err}");
    assert_eq!(r.file(TARGET).destinations[0].status, DestStatus::Verified);
    assert!(r.report.destinations[1].mhl.is_empty());
    assert!(!r.report.destinations[0].mhl.is_empty());
}

#[test]
fn silently_dropped_writes_are_caught_by_readback() {
    for opens in [Some(1), None] {
        let f = fixture();
        let io = FaultIo::new(
            &f.base,
            vec![rule(D1, TARGET, Fault::DropWrite(150_000), opens)],
        );
        let r = start(&f, &f.spec(VerifyMode::Dest), &io);
        if opens.is_some() {
            assert_eq!(r.report.outcome, Outcome::Verified);
            assert_eq!(r.retries(Some(0)), 1);
        } else {
            assert_eq!(r.report.outcome, Outcome::Failed);
            assert_not_safe(&r);
            dest_error(&r, TARGET, 0);
        }
    }
}

#[test]
fn eio_on_write_never_verifies() {
    for opens in [Some(1), None] {
        let f = fixture();
        let io = FaultIo::new(
            &f.base,
            vec![rule(D1, TARGET, Fault::EioWrite(70_000), opens)],
        );
        let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
        if opens.is_none() {
            assert_eq!(r.report.outcome, Outcome::Failed);
            assert_not_safe(&r);
            dest_error(&r, TARGET, 0);
            assert_eq!(r.file(TARGET).destinations[1].status, DestStatus::Verified);
        }
    }
}

#[test]
fn eio_on_readback_never_verifies() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![rule(D2, TARGET, Fault::EioRead(10), None)]);
    let r = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    dest_error(&r, TARGET, 1);
}

#[test]
fn bad_readback_reads_are_never_verified() {
    // The copy on disk is fine; the readback path flips a bit (bad cable on
    // read). Must not verify; a second clean readback after the re-copy may.
    for opens in [Some(1), None] {
        let f = fixture();
        let io = FaultIo::new(&f.base, vec![rule(D1, TARGET, Fault::FlipRead(1), opens)]);
        let r = start(&f, &f.spec(VerifyMode::Dest), &io);
        if opens.is_some() {
            assert_eq!(r.report.outcome, Outcome::Verified);
        } else {
            assert_eq!(r.report.outcome, Outcome::Failed);
            assert_not_safe(&r);
        }
    }
}

#[test]
fn mismatch_on_all_destinations_suspects_source_or_ram() {
    let f = fixture();
    let io = FaultIo::new(
        &f.base,
        vec![
            rule(D1, TARGET, Fault::FlipWrite(5), None),
            rule(D2, TARGET, Fault::FlipWrite(5), None),
        ],
    );
    let r = start(&f, &f.spec(VerifyMode::Dest), &io);
    assert_eq!(r.report.outcome, Outcome::Failed);
    assert_not_safe(&r);
    let err = r.file(TARGET).source_error.clone().unwrap();
    assert!(err.contains("source read or host RAM"), "{err}");
}

#[test]
fn disk_full_mid_copy_is_partial_and_resumes_after_freeing_space() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![]).full_at(D2, 400_000);
    let r1 = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r1.report.outcome, Outcome::Partial);
    assert_eq!(r1.report.outcome.exit_code(), 2);
    assert_eq!(r1.report.destinations[1].state, DestinationState::Full);
    assert_eq!(r1.report.destinations[0].failed_files, 0);
    assert!(r1
        .report
        .files
        .iter()
        .all(|x| x.destinations[0].status == DestStatus::Verified));
    assert_not_safe(&r1);

    io.device(D2).heal();
    let r2 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r2.report.outcome, Outcome::Verified);
    assert!(r2.report.safe_to_format.safe);
}

#[test]
fn destination_unplugged_mid_copy_is_lost_and_resumes_on_reconnect() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![]).vanish_at(D1, 300_000);
    let r1 = start(&f, &f.spec(VerifyMode::SourceDest), &io);
    assert_eq!(r1.report.outcome, Outcome::Partial);
    assert_eq!(r1.report.destinations[0].state, DestinationState::Lost);
    assert!(r1
        .report
        .files
        .iter()
        .all(|x| x.destinations[1].status == DestStatus::Verified));
    assert_not_safe(&r1);

    // Still unplugged: resume keeps it lost and claims nothing.
    let r2 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r2.report.outcome, Outcome::Partial);

    io.device(D1).heal();
    let r3 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r3.report.outcome, Outcome::Verified);
    assert!(r3.report.safe_to_format.safe);
}

#[test]
fn destination_unplugged_during_readback_is_lost() {
    let f = fixture();
    let total: u64 = (0..4).map(|i| 250_000 + i * 50_000).sum::<u64>() + 7;
    // All writes done; vanish half-way through the readback.
    let io = FaultIo::new(&f.base, vec![]).vanish_at(D2, total + total / 2);
    let r1 = start(&f, &f.spec(VerifyMode::Dest), &io);
    assert_eq!(
        r1.report.outcome,
        Outcome::Partial,
        "{:#?}",
        r1.report.destinations
    );
    assert_eq!(r1.report.destinations[1].state, DestinationState::Lost);
    assert_not_safe(&r1);
    let reasons = &r1.report.safe_to_format.reasons;
    assert!(
        reasons
            .iter()
            .any(|r| r.starts_with("destination 1 (") && r.contains(") dropped out: ")),
        "{reasons:?}"
    );

    io.device(D2).heal();
    let r2 = resume(&f, &r1.report.job_id, &io);
    assert_eq!(r2.report.outcome, Outcome::Verified);
}

#[test]
fn inline_mode_never_claims_verified_or_safe() {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![rule(D1, TARGET, Fault::FlipWrite(5), None)]);
    let r = start(&f, &f.spec(VerifyMode::Inline), &io);
    assert_ne!(r.report.outcome, Outcome::Verified);
    assert!(!r.report.safe_to_format.safe);
}

// ---------------------------------------------------------------------------
// A drive that becomes very slow: named in a warning, and nothing else.
// ---------------------------------------------------------------------------

/// Runs with one device slowing to 0.65 MB/s after `at` bytes. Returns the
/// slow-drive warnings as (destination, stage).
fn slow_run(dev: &str, at: u64) -> (Run, Vec<(Option<usize>, wrangle_core::Stage)>) {
    let f = fixture();
    let io = FaultIo::new(&f.base, vec![]).slow_at(dev, at, Duration::from_millis(100));
    let mut o = opts(&io);
    o.slow_drive = SlowDrive {
        window: Duration::from_millis(400),
        floor: 1e6,
        min_file: 64 << 10,
        ..SlowDrive::default()
    };
    let mut events = Vec::new();
    let s = f.spec(VerifyMode::SourceDest);
    let report =
        wrangle_core::start(&s, &mut f.journal(), &o, &mut |e| events.push(e.clone())).unwrap();
    let r = Run { report, events };
    assert_invariant(&f, &r.report);
    assert_eq!(r.report.outcome, Outcome::Verified, "slow is not wrong");
    assert!(r.report.safe_to_format.safe);
    let live = r
        .events
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::Warning {
                    warning: Warning::SlowDrive { .. }
                }
            )
        })
        .count();
    let v: Vec<_> = r
        .report
        .warnings
        .iter()
        .filter_map(|w| match w {
            Warning::SlowDrive {
                destination, stage, ..
            } => Some((*destination, *stage)),
            _ => None,
        })
        .collect();
    assert_eq!(live, v.len(), "warned live and in the report");
    (r, v)
}

#[test]
fn a_destination_that_becomes_slow_while_copying_is_named_once() {
    let (r, v) = slow_run(D1, 300_000);
    assert_eq!(v, [(Some(0), wrangle_core::Stage::Copy)]);
    let w = r.report.warnings.iter().map(|w| w.to_string());
    assert!(w.clone().any(|w| w.contains(D1) && w.contains("slow")));
}

#[test]
fn a_destination_that_becomes_slow_while_verifying_is_named() {
    // The copy moves 1.3 MB.
    let (_, v) = slow_run(D2, 1_400_000);
    assert_eq!(v, [(Some(1), wrangle_core::Stage::Verify)]);
}

#[test]
fn a_slow_source_is_named_and_not_the_drives_waiting_for_it() {
    let (_, v) = slow_run(SRC, 300_000);
    assert_eq!(v, [(None, wrangle_core::Stage::Copy)]);
}

// ---------------------------------------------------------------------------
// Seeded random sweep: mixed faults, invariant only.
// ---------------------------------------------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn random_fault_sweep_never_claims_false_verified_or_safe() {
    let seeds: u64 = std::env::var("WRANGLE_FAULT_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let devices = [SRC, D1, D2];
    let files = [
        "A002C000.MOV",
        "A002C001.MOV",
        TARGET,
        "A002C003.MOV",
        "A002.XML",
    ];
    for seed in 0..seeds {
        let mut g = Lcg(seed * 7919 + 17);
        let f = fixture();
        let mode = [VerifyMode::SourceDest, VerifyMode::Dest][g.below(2) as usize];
        let mut rules = Vec::new();
        for _ in 0..1 + g.below(3) {
            let at = g.below(400_000);
            let fault = match g.below(7) {
                0 => Fault::FlipRead(at),
                1 => Fault::FlipWrite(at),
                2 => Fault::ShortReads(512 + g.below(70_000) as usize),
                3 => Fault::TruncateRead(at),
                4 => Fault::DropWrite(at),
                5 => Fault::EioRead(at),
                _ => Fault::EioWrite(at),
            };
            let opens = match g.below(3) {
                0 => None,
                n => Some(n as u32),
            };
            let mut device = devices[g.below(3) as usize];
            let mut opens = opens;
            if device == SRC && matches!(fault, Fault::FlipRead(_)) {
                // A source read that returns the same wrong bytes every
                // time is undetectable without an independent reference
                // (source MHL): see docs/VERIFICATION.md. `dest` mode cannot
                // see even a one-off one. Keep the sweep to what the mode
                // promises to catch.
                if mode == VerifyMode::Dest {
                    device = D1;
                } else {
                    opens = Some(1);
                }
            }
            rules.push(rule(
                device,
                files[g.below(files.len() as u64) as usize],
                fault,
                opens,
            ));
        }
        let mut desc: Vec<String> = rules
            .iter()
            .map(|r| format!("{}:{}:{:?}:{:?}", r.device, r.file, r.fault, r.opens))
            .collect();
        let io = FaultIo::new(&f.base, rules);
        match g.below(4) {
            0 => {
                let (d, at) = (devices[1 + g.below(2) as usize], g.below(2_000_000));
                desc.push(format!("{d} full at {at}"));
                io.full_at(d, at);
            }
            1 => {
                let (d, at) = (devices[g.below(3) as usize], g.below(3_000_000));
                desc.push(format!("{d} vanishes at {at}"));
                io.vanish_at(d, at);
            }
            _ => {}
        }
        eprintln!("seed {seed}: {mode:?} {desc:?}");
        let r = start(&f, &f.spec(mode), &io);
        // A healed resume must not claim anything false either.
        if matches!(r.report.outcome, Outcome::Partial | Outcome::Paused) {
            for d in devices {
                io.device(d).heal();
            }
            resume(&f, &r.report.job_id, &io);
        }
    }
}
