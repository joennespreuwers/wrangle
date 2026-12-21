//! Journal, resume, retry and drop-out behaviour (plan §3.6, §5.2–5.4).
//! Each test asserts what was verified AND that nothing false was claimed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::{
    DestStatus, DestinationState, Event, JobControl, JobError, JobSpec, Outcome, RunOptions, Stage,
    VerifyMode,
};
use wrangle_io::AlignedBuf;

struct Fixture {
    dir: tempfile::TempDir,
    src: PathBuf,
    d1: PathBuf,
    d2: PathBuf,
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 13 + seed as usize) % 251) as u8)
        .collect()
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("A002");
    let d1 = dir.path().join("SSD_1");
    let d2 = dir.path().join("SSD_2");
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    for p in [&d1, &d2] {
        fs::create_dir(p).unwrap();
    }
    for i in 0..6u8 {
        fs::write(
            src.join(format!("CLIPS/A002C00{i}.MOV")),
            pattern(1_500_000 + i as usize * 1000, i),
        )
        .unwrap();
    }
    Fixture { dir, src, d1, d2 }
}

fn spec(f: &Fixture) -> JobSpec {
    let mut s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
    s.chunk_size = 256 << 10;
    s.buffers = 8;
    s
}

fn opts() -> RunOptions {
    RunOptions {
        retry_backoff: Duration::from_millis(5),
        ..RunOptions::default()
    }
}

/// Runs `action` when the copy opens its `at`-th source file (0-based).
/// Deterministic, unlike acting on a (throttled) progress event, which a
/// fast machine can finish the whole copy before.
struct OnOpen {
    action: Box<dyn Fn() + Send + Sync>,
    at: u32,
    opened: AtomicU32,
}

fn is_source(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "A002")
        && !path
            .components()
            .any(|c| c.as_os_str() == "SSD_1" || c.as_os_str() == "SSD_2")
}

impl Io for OnOpen {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>> {
        if is_source(path) && self.opened.fetch_add(1, Ordering::SeqCst) == self.at {
            (self.action)();
        }
        RealIo.open_read(path)
    }
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>> {
        RealIo.create_new(path)
    }
    fn rename_noreplace(&self, a: &Path, b: &Path) -> io::Result<()> {
        RealIo.rename_noreplace(a, b)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        RealIo.sync_dir(d)
    }
}

/// Options whose job pauses when the copy reaches source file `at`.
fn pausing_opts(at: u32) -> RunOptions {
    let control = JobControl::new();
    let c = control.clone();
    RunOptions {
        io: Arc::new(OnOpen {
            action: Box::new(move || c.pause()),
            at,
            opened: AtomicU32::new(0),
        }),
        control,
        ..opts()
    }
}

fn journal(f: &Fixture) -> Journal {
    Journal::open(&f.dir.path().join("journal/wrangle.db")).unwrap()
}

fn assert_copies_identical(f: &Fixture) {
    for d in [&f.d1, &f.d2] {
        for e in fs::read_dir(f.src.join("CLIPS")).unwrap() {
            let e = e.unwrap();
            let copy = d.join("A002/CLIPS").join(e.file_name());
            assert_eq!(fs::read(&copy).unwrap(), fs::read(e.path()).unwrap());
        }
    }
}

#[test]
fn pause_then_resume_finishes_without_recopying_verified_files() {
    let f = fixture();
    let mut j = journal(&f);
    // Pause a third of the way in.
    let r1 = wrangle_core::start(&spec(&f), &mut j, &pausing_opts(2), &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);
    assert_eq!(r1.outcome.exit_code(), 5);
    let written_before = r1
        .files
        .iter()
        .filter(|x| {
            x.destinations
                .iter()
                .all(|d| d.status != DestStatus::Pending)
        })
        .count();
    assert!(written_before < 6, "paused before the end");
    // No temp files may look like final files; no false verified.
    for x in &r1.files {
        for d in &x.destinations {
            assert!(!matches!(d.status, DestStatus::Failed(_)));
        }
    }

    // Resume with a fresh control.
    let r2 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.files);
    assert_eq!(r2.job_id, r1.job_id);
    assert_copies_identical(&f);
}

#[test]
fn resume_after_simulated_crash_cleans_temp_files() {
    let f = fixture();
    let mut j = journal(&f);
    let r1 = wrangle_core::start(&spec(&f), &mut j, &pausing_opts(2), &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);

    // Simulate a crash mid-write: a leftover temp file, and a final file
    // whose journal entry never reached `written`.
    let pending = r1
        .files
        .iter()
        .find(|x| x.destinations[0].status == DestStatus::Pending)
        .expect("some file still pending");
    let final_path = f.d1.join("A002").join(&pending.path);
    let temp = final_path.with_file_name(format!(
        ".{}.wrangle-part",
        final_path.file_name().unwrap().to_string_lossy()
    ));
    fs::write(&temp, b"half a file").unwrap();
    fs::write(&final_path, b"garbage the journal doesn't know about").unwrap();

    // The temp file is ours and goes. The final file may not be ours (the
    // journal never saw it written): it is checked, reported and kept.
    let r2 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert!(!temp.exists(), "temp leftovers are removed on resume");
    assert_eq!(r2.outcome, Outcome::Failed);
    assert!(!r2.safe_to_format.safe);
    assert_eq!(
        fs::read(&final_path).unwrap(),
        b"garbage the journal doesn't know about"
    );
    let x = r2.files.iter().find(|x| x.path == pending.path).unwrap();
    assert!(
        matches!(&x.destinations[0].status, DestStatus::Failed(e) if e.contains("already at the destination"))
    );

    // Moved away: the next resume copies it.
    fs::remove_file(&final_path).unwrap();
    let r3 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r3.outcome, Outcome::Verified);
    assert_copies_identical(&f);
}

#[test]
fn resume_refuses_a_different_card() {
    let f = fixture();
    let mut j = journal(&f);
    let o = opts();
    o.control.pause(); // stop immediately
    let r1 = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);

    // Card formatted and re-shot with the same label.
    fs::write(f.src.join("CLIPS/A002C009.MOV"), b"new take").unwrap();
    match wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}) {
        Err(JobError::CannotResume(m)) => {
            assert!(m.contains("not the card this job copied"), "{m}")
        }
        other => panic!("expected refusal, got {:?}", other.map(|r| r.outcome)),
    }
}

#[test]
fn cancelled_job_cannot_resume() {
    let f = fixture();
    let mut j = journal(&f);
    let o = opts();
    o.control.cancel();
    let r1 = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Cancelled);
    assert!(matches!(
        wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}),
        Err(JobError::CannotResume(_))
    ));
}

#[test]
fn one_bad_readback_is_recopied_and_then_verifies() {
    let f = fixture();
    let target = f.d2.join("A002/CLIPS/A002C003.MOV");
    let mut corrupted = false;
    let mut retries = 0;
    let mut on_event = |e: &Event| match e {
        Event::Stage {
            stage: Stage::Verify,
        } if !corrupted => {
            corrupted = true;
            let mut b = fs::read(&target).unwrap();
            b[1000] ^= 0x01;
            // Rewrite in place (same size) and flush.
            let mut fh = fs::OpenOptions::new().write(true).open(&target).unwrap();
            io::Write::write_all(&mut fh, &b).unwrap();
            fh.sync_all().unwrap();
        }
        Event::Retry {
            destination: Some(1),
            ..
        } => retries += 1,
        _ => {}
    };
    let r = wrangle_core::run(&spec(&f), &mut on_event).unwrap();
    assert_eq!(retries, 1, "exactly one re-copy");
    assert_eq!(r.outcome, Outcome::Verified);
    assert_copies_identical(&f);
}

// "Unplugging" is simulated by renaming the destination folder, which
// Windows refuses while files in it are open.
#[cfg_attr(windows, ignore = "cannot rename a folder with open files on Windows")]
#[test]
fn lost_destination_leaves_the_others_verified_and_is_resumable() {
    let f = fixture();
    let mut j = journal(&f);
    let lost_root = f.d2.join("A002");
    let parked = f.dir.path().join("parked");
    let unplugged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (from, to, flag) = (lost_root.clone(), parked.clone(), Arc::clone(&unplugged));
    let o = RunOptions {
        // "Unplug" a third of the way in: move the destination folder away.
        io: Arc::new(OnOpen {
            action: Box::new(move || {
                fs::rename(&from, &to).unwrap();
                flag.store(true, Ordering::SeqCst);
            }),
            at: 2,
            opened: AtomicU32::new(0),
        }),
        ..opts()
    };
    let r1 = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert!(unplugged.load(Ordering::SeqCst));
    assert_eq!(r1.outcome, Outcome::Partial, "{:#?}", r1.destinations);
    assert_eq!(r1.outcome.exit_code(), 2);
    assert_eq!(r1.destinations[1].state, DestinationState::Lost);
    assert_eq!(
        r1.destinations[0].verified_files, 6,
        "the other destination finished"
    );

    // "Plug back in" and resume.
    fs::rename(&parked, &lost_root).unwrap();
    let r2 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.destinations);
    assert_copies_identical(&f);
}

// ---------------------------------------------------------------------------
// Fault-injecting I/O
// ---------------------------------------------------------------------------

/// Fails the first `fail_reads` opens of files whose name ends with `suffix`.
struct FlakyReads {
    suffix: &'static str,
    fail_reads: u32,
    seen: AtomicU32,
}

fn source_only(suffix: &'static str, fails: u32) -> Arc<dyn Io> {
    Arc::new(SourceFaults(FlakyReads {
        suffix,
        fail_reads: fails,
        seen: AtomicU32::new(0),
    }))
}

/// Applies `FlakyReads` to source paths only (paths under the card folder).
struct SourceFaults(FlakyReads);

impl Io for SourceFaults {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>> {
        if is_source(path)
            && path.to_string_lossy().ends_with(self.0.suffix)
            && self.0.seen.fetch_add(1, Ordering::SeqCst) < self.0.fail_reads
        {
            return Err(io::Error::other("simulated EIO"));
        }
        RealIo.open_read(path)
    }
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>> {
        RealIo.create_new(path)
    }
    fn rename_noreplace(&self, a: &Path, b: &Path) -> io::Result<()> {
        RealIo.rename_noreplace(a, b)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        RealIo.sync_dir(d)
    }
}

#[test]
fn transient_source_read_errors_are_retried() {
    let f = fixture();
    let mut j = journal(&f);
    let o = RunOptions {
        io: source_only("A002C001.MOV", 2),
        ..opts()
    };
    let mut retries = 0;
    let r = wrangle_core::start(&spec(&f), &mut j, &o, &mut |e| {
        if let Event::Retry {
            destination: None, ..
        } = e
        {
            retries += 1;
        }
    })
    .unwrap();
    assert_eq!(retries, 2);
    assert_eq!(r.outcome, Outcome::Verified);
    assert_copies_identical(&f);
}

#[test]
fn persistent_source_read_errors_fail_only_that_file() {
    let f = fixture();
    let mut j = journal(&f);
    let o = RunOptions {
        io: source_only("A002C001.MOV", 100),
        ..opts()
    };
    let r = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    let bad = r
        .files
        .iter()
        .find(|x| x.path.ends_with("A002C001.MOV"))
        .unwrap();
    assert!(bad
        .source_error
        .as_deref()
        .unwrap()
        .contains("after 3 attempts"));
    assert!(bad
        .destinations
        .iter()
        .all(|d| d.status == DestStatus::Pending));
    assert!(!f.d1.join("A002/CLIPS/A002C001.MOV").exists());
    let good = r.files.iter().filter(|x| x.source_error.is_none()).count();
    assert_eq!(good, 5);
    assert!(r
        .files
        .iter()
        .filter(|x| x.source_error.is_none())
        .all(|x| x
            .destinations
            .iter()
            .all(|d| d.status == DestStatus::Verified)));
}

/// A reader whose bytes are flipped at one offset: a flaky card reader.
struct BitFlipRead {
    inner: Box<dyn ReadFile>,
    at: u64,
    pos: u64,
}

impl ReadFile for BitFlipRead {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn bypass(&self) -> wrangle_io::CacheBypass {
        self.inner.bypass()
    }
    fn read_chunk(&mut self, buf: &mut AlignedBuf) -> io::Result<usize> {
        let n = self.inner.read_chunk(buf)?;
        if self.at >= self.pos && self.at < self.pos + n as u64 {
            buf[(self.at - self.pos) as usize] ^= 0x10;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Flips a bit in the FIRST source read of one file only.
struct FlipFirstSourceRead {
    suffix: &'static str,
    done: AtomicU32,
}

impl Io for FlipFirstSourceRead {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>> {
        let r = RealIo.open_read(path)?;
        let is_source = !path
            .components()
            .any(|c| c.as_os_str() == "SSD_1" || c.as_os_str() == "SSD_2");
        if is_source
            && path.to_string_lossy().ends_with(self.suffix)
            && self.done.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Ok(Box::new(BitFlipRead {
                inner: r,
                at: 777_777,
                pos: 0,
            }));
        }
        Ok(r)
    }
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>> {
        RealIo.create_new(path)
    }
    fn rename_noreplace(&self, a: &Path, b: &Path) -> io::Result<()> {
        RealIo.rename_noreplace(a, b)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        RealIo.sync_dir(d)
    }
}

#[test]
fn bad_read_during_copy_is_caught_by_source_verification() {
    // The copies are consistent with each other (all made from the same bad
    // read) — only the independent second source read can catch this.
    let f = fixture();
    let mut j = journal(&f);
    let o = RunOptions {
        io: Arc::new(FlipFirstSourceRead {
            suffix: "A002C004.MOV",
            done: AtomicU32::new(0),
        }),
        ..opts()
    };
    let r = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    let bad = r
        .files
        .iter()
        .find(|x| x.path.ends_with("A002C004.MOV"))
        .unwrap();
    assert!(bad
        .source_error
        .as_deref()
        .unwrap()
        .starts_with("source read is unstable"));

    // In `dest` mode the same fault would go unnoticed by readback; this is
    // exactly why source+dest is the on-set default (plan §3.3).
    let g = fixture();
    let mut s = spec(&g);
    s.mode = VerifyMode::Dest;
    let o = RunOptions {
        io: Arc::new(FlipFirstSourceRead {
            suffix: "A002C004.MOV",
            done: AtomicU32::new(0),
        }),
        ..opts()
    };
    let r = wrangle_core::start(&s, &mut journal(&g), &o, &mut |_| {}).unwrap();
    assert_eq!(
        r.outcome,
        Outcome::Verified,
        "dest mode cannot see a bad source read"
    );
}

#[test]
fn journal_persists_across_reopen() {
    let f = fixture();
    let path = f.dir.path().join("j2/wrangle.db");
    let o = opts();
    o.control.pause();
    let id = {
        let mut j = Journal::open(&path).unwrap();
        wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {})
            .unwrap()
            .job_id
    };
    let mut j = Journal::open(&path).unwrap();
    let jobs = j.list_jobs(10).unwrap();
    assert_eq!(jobs[0].id, id);
    assert_eq!(jobs[0].phase, "paused");
    let r = wrangle_core::resume(&id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
}

/// The job stopped before its card folder existed on a drive (a crash right
/// after the journal row, or someone removed the empty folder): with the
/// drive itself present, resume creates the folder and copies, instead of
/// calling the drive "not connected" forever.
#[test]
fn resume_recreates_a_missing_card_folder_on_a_present_drive() {
    let f = fixture();
    let mut j = journal(&f);
    let r1 = wrangle_core::start(&spec(&f), &mut j, &pausing_opts(0), &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);
    fs::remove_dir_all(f.d2.join("A002")).unwrap();
    let r2 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.files);
    assert_copies_identical(&f);
}

/// A card that comes back at another mount path (`NO NAME 1`) and a drive
/// that comes back in another dock: resume follows both when told where.
#[test]
fn resume_follows_a_card_and_a_drive_at_new_paths() {
    let f = fixture();
    let mut j = journal(&f);
    let o = opts();
    o.control.pause(); // stop before anything is copied
    let r1 = wrangle_core::start(&spec(&f), &mut j, &o, &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);

    // The card remounts under another name; drive 2 moves too.
    let card2 = f.dir.path().join("A002 1");
    let drive2 = f.dir.path().join("SSD_2 1");
    fs::rename(&f.src, &card2).unwrap();
    fs::rename(&f.d2, &drive2).unwrap();

    // Without the new paths: refused, and the message says what to do.
    match wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}) {
        Err(JobError::CannotResume(m)) => assert!(m.contains("--source"), "{m}"),
        other => panic!("expected refusal, got {:?}", other.map(|r| r.outcome)),
    }

    // A different card at the new path is refused.
    let other = f.dir.path().join("OTHER");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("X.MOV"), b"x").unwrap();
    let bad = wrangle_core::Moved {
        source: Some(other),
        dests: Vec::new(),
    };
    match wrangle_core::resume_moved(&r1.job_id, &mut j, &opts(), &bad, &mut |_| {}) {
        Err(JobError::CannotResume(m)) => assert!(m.contains("not the card"), "{m}"),
        other => panic!("expected refusal, got {:?}", other.map(|r| r.outcome)),
    }

    let moved = wrangle_core::Moved {
        source: Some(card2.clone()),
        dests: vec![(1, drive2.clone())],
    };
    let r2 = wrangle_core::resume_moved(&r1.job_id, &mut j, &opts(), &moved, &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.destinations);
    for x in &r2.files {
        let want = fs::read(card2.join(&x.path)).unwrap();
        assert_eq!(fs::read(f.d1.join("A002").join(&x.path)).unwrap(), want);
        assert_eq!(fs::read(drive2.join("A002").join(&x.path)).unwrap(), want);
    }
    // The new paths are kept in the journal.
    let data = j.load(&r1.job_id).unwrap().unwrap();
    assert_eq!(data.job.source, fs::canonicalize(&card2).unwrap());
    // Still named after the card, not the path it came back at.
    assert_eq!(r2.card_name.as_deref(), Some("A002"));
    assert_eq!(
        data.dests[1].root,
        fs::canonicalize(&drive2).unwrap().join("A002")
    );
}

#[test]
fn a_paused_selection_resumes_with_only_its_files() {
    let f = fixture();
    let mut j = journal(&f);
    let mut names: Vec<_> = fs::read_dir(f.src.join("CLIPS"))
        .unwrap()
        .map(|e| PathBuf::from("CLIPS").join(e.unwrap().file_name()))
        .collect();
    names.sort();
    names.truncate(3);
    let mut s = spec(&f);
    s.selection = names.clone();
    let r1 = wrangle_core::start(&s, &mut j, &pausing_opts(1), &mut |_| {}).unwrap();
    assert_eq!(r1.outcome, Outcome::Paused);

    // Another file on the card changes nothing for the selected ones.
    fs::write(f.src.join("CLIPS/LATER.MOV"), b"new").unwrap();
    drop(j);
    let mut j = journal(&f);
    let r2 = wrangle_core::resume(&r1.job_id, &mut j, &opts(), &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.files);
    assert_eq!(r2.files.len(), 3);
    assert!(!r2.safe_to_format.safe);
    assert_eq!(fs::read_dir(f.d1.join("A002/CLIPS")).unwrap().count(), 3);
}
