//! End-to-end engine tests. The core rule under test: Wrangle must never
//! report "verified" for data that isn't identical on the media.
//!
//! Faults are injected from the event callback, which runs on the engine
//! thread at well-defined points (e.g. right before verification starts).
//! The full fault-injection filesystem (plan §8.1) comes in Phase 1.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use wrangle_core::{
    DestStatus, Event, JobError, JobSpec, Outcome, PreflightError, Stage, VerifyMode,
};

struct Fixture {
    _dir: tempfile::TempDir,
    src: PathBuf,
    d1: PathBuf,
    d2: PathBuf,
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 7 + seed as usize) % 251) as u8)
        .collect()
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("A001");
    let d1 = dir.path().join("SHUTTLE_1");
    let d2 = dir.path().join("RAID_01");
    for p in [&d1, &d2] {
        fs::create_dir(p).unwrap();
    }
    fs::create_dir_all(src.join("CLIPS/A001C001.RDM")).unwrap();
    fs::create_dir_all(src.join("EMPTY")).unwrap();
    fs::write(
        src.join("CLIPS/A001C001.RDM/A001C001_001.R3D"),
        pattern(3 << 20, 1),
    )
    .unwrap();
    fs::write(
        src.join("CLIPS/A001C001.RDM/A001C001_002.R3D"),
        pattern(100_003, 2),
    )
    .unwrap();
    fs::write(src.join("CLIPS/.hidden_sidecar.xml"), b"<xml/>").unwrap();
    fs::write(src.join("zero.bin"), b"").unwrap();
    fs::write(src.join(".DS_Store"), b"junk").unwrap();
    Fixture {
        _dir: dir,
        src,
        d1,
        d2,
    }
}

fn spec(f: &Fixture, mode: VerifyMode) -> JobSpec {
    let mut s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
    s.mode = mode;
    s.chunk_size = 1 << 20;
    s.buffers = 8;
    s
}

fn overwrite_byte(p: &Path, offset: u64) {
    let mut fh = OpenOptions::new().write(true).open(p).unwrap();
    fh.seek(SeekFrom::Start(offset)).unwrap();
    let orig = fs::read(p).unwrap()[offset as usize];
    fh.write_all(&[orig ^ 0xFF]).unwrap();
    fh.sync_all().unwrap();
}

#[test]
fn clean_offload_verifies_and_copies_exactly() {
    let f = fixture();
    let r = wrangle_core::run(&spec(&f, VerifyMode::SourceDest), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(r.files.len(), 4);
    for d in [&f.d1, &f.d2] {
        let root = d.join("A001");
        for rel in [
            "CLIPS/A001C001.RDM/A001C001_001.R3D",
            "CLIPS/A001C001.RDM/A001C001_002.R3D",
            "CLIPS/.hidden_sidecar.xml",
            "zero.bin",
        ] {
            assert_eq!(
                fs::read(root.join(rel)).unwrap(),
                fs::read(f.src.join(rel)).unwrap(),
                "{rel}"
            );
            let (a, b) = (
                fs::metadata(root.join(rel)).unwrap().modified().unwrap(),
                fs::metadata(f.src.join(rel)).unwrap().modified().unwrap(),
            );
            assert_eq!(a, b, "mtime preserved for {rel}");
        }
        assert!(root.join("EMPTY").is_dir(), "empty folders kept");
        assert!(!root.join(".DS_Store").exists(), "OS junk not copied");
        // No temp files left behind.
        let leftovers = walk(&root)
            .into_iter()
            .filter(|p| p.to_string_lossy().ends_with(".wrangle-part"))
            .count();
        assert_eq!(leftovers, 0);
    }
    assert_eq!(r.ignored, vec![".DS_Store".to_string()]);
    for file in &r.files {
        assert_eq!(file.source_hash, file.source_verify_hash);
        assert!(file
            .destinations
            .iter()
            .all(|d| d.status == DestStatus::Verified));
    }
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in fs::read_dir(p).unwrap() {
        let e = e.unwrap().path();
        if e.is_dir() {
            out.extend(walk(&e));
        } else {
            out.push(e);
        }
    }
    out
}

#[test]
fn corrupted_destination_is_never_verified() {
    let f = fixture();
    let target = f.d2.join("A001/CLIPS/A001C001.RDM/A001C001_001.R3D");
    let mut on_event = |e: &Event| {
        if let Event::Stage {
            stage: Stage::Verify,
        } = e
        {
            overwrite_byte(&target, 2_000_000);
        }
    };
    let r = wrangle_core::run(&spec(&f, VerifyMode::Dest), &mut on_event).unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    let file = r
        .files
        .iter()
        .find(|x| x.path.ends_with("_001.R3D"))
        .unwrap();
    assert_eq!(file.destinations[0].status, DestStatus::Verified);
    assert!(
        matches!(&file.destinations[1].status, DestStatus::Failed(m) if m.contains("checksum mismatch")),
        "{:?}",
        file.destinations[1].status
    );
    assert_eq!(r.destinations[1].failed_files, 1);
}

#[test]
fn unstable_source_read_fails_the_file() {
    let f = fixture();
    let target = f.src.join("CLIPS/A001C001.RDM/A001C001_002.R3D");
    let mut on_event = |e: &Event| {
        if let Event::Stage {
            stage: Stage::Verify,
        } = e
        {
            // Same size, different bytes: what a flaky reader looks like.
            overwrite_byte(&target, 50_000);
        }
    };
    let r = wrangle_core::run(&spec(&f, VerifyMode::SourceDest), &mut on_event).unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    let file = r
        .files
        .iter()
        .find(|x| x.path.ends_with("_002.R3D"))
        .unwrap();
    assert!(file
        .source_error
        .as_deref()
        .unwrap()
        .starts_with("source read is unstable"));
}

#[test]
fn source_modified_during_copy_fails_the_file() {
    let f = fixture();
    // Sorts first, so the first progress event (after its first 1 MiB chunk)
    // lands in the middle of this file.
    let target = f.src.join("00_recording.mov");
    fs::write(&target, pattern(3 << 20, 9)).unwrap();
    let mut done = false;
    let mut on_event = |e: &Event| {
        if let Event::Progress {
            stage: Stage::Copy,
            done_bytes,
            ..
        } = e
        {
            if !done {
                assert!(
                    *done_bytes > 0 && *done_bytes < 3 << 20,
                    "fault lands mid-file"
                );
                done = true;
                // A recorder still writing to the card.
                OpenOptions::new()
                    .append(true)
                    .open(&target)
                    .unwrap()
                    .write_all(b"more")
                    .unwrap();
            }
        }
    };
    let r = wrangle_core::run(&spec(&f, VerifyMode::Dest), &mut on_event).unwrap();
    assert!(done);
    assert_eq!(r.outcome, Outcome::Failed);
    let file = r
        .files
        .iter()
        .find(|x| x.path == "00_recording.mov")
        .unwrap();
    assert_eq!(
        file.source_error.as_deref(),
        Some("source modified during copy")
    );
    // The half-copied file must not appear under its final name, and its temp
    // file must be gone.
    for d in [&f.d1, &f.d2] {
        let p = d.join("A001/00_recording.mov");
        assert!(!p.exists(), "{} must not exist", p.display());
        assert!(!p.with_file_name(".00_recording.mov.wrangle-part").exists());
    }
    // Other files are unaffected.
    let other = r
        .files
        .iter()
        .find(|x| x.path.ends_with("_001.R3D"))
        .unwrap();
    assert!(other
        .destinations
        .iter()
        .all(|d| d.status == DestStatus::Verified));
}

#[test]
fn inline_mode_is_never_verified() {
    let f = fixture();
    let r = wrangle_core::run(&spec(&f, VerifyMode::Inline), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::CopiedUnverified);
    assert!(r.files.iter().all(|x| x
        .destinations
        .iter()
        .all(|d| d.status == DestStatus::Copied)));
}

#[test]
fn preflight_refusals_write_nothing() {
    let f = fixture();

    // Destination inside the source.
    let inside = f.src.join("CLIPS");
    let s = JobSpec::new(&f.src, vec![inside]);
    assert!(matches!(
        wrangle_core::run(&s, &mut |_| {}),
        Err(JobError::Preflight(PreflightError::Nested { .. }))
    ));

    // Missing destination.
    let s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d1.join("nope")]);
    assert!(matches!(
        wrangle_core::run(&s, &mut |_| {}),
        Err(JobError::Preflight(PreflightError::DestinationMissing(_)))
    ));
    assert!(
        !f.d1.join("A001").exists(),
        "nothing written on the valid destination"
    );

    // Same destination twice.
    let s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d1.clone()]);
    assert!(matches!(
        wrangle_core::run(&s, &mut |_| {}),
        Err(JobError::Preflight(PreflightError::DuplicateDestination(_)))
    ));

    // Target already exists and the policy is `fail` (merging is covered
    // in tests/merge.rs): refuse, touch nothing.
    fs::create_dir(f.d2.join("A001")).unwrap();
    fs::write(f.d2.join("A001/keep.txt"), b"precious").unwrap();
    let mut s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
    s.existing = wrangle_core::ExistingFolder::Fail;
    assert!(matches!(
        wrangle_core::run(&s, &mut |_| {}),
        Err(JobError::Preflight(PreflightError::TargetExists(_)))
    ));
    assert_eq!(fs::read(f.d2.join("A001/keep.txt")).unwrap(), b"precious");
    assert!(!f.d1.join("A001").exists());
}

#[test]
fn many_small_files() {
    // More files than any internal channel depth, to catch pipeline stalls.
    let f = fixture();
    let many = f.src.join("DCIM/100CANON");
    fs::create_dir_all(&many).unwrap();
    for i in 0..1500 {
        fs::write(
            many.join(format!("IMG_{i:04}.JPG")),
            pattern(i % 9000, i as u8),
        )
        .unwrap();
    }
    let r = wrangle_core::run(&spec(&f, VerifyMode::SourceDest), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(r.files.len(), 1504);
}

/// A destination that holds the source somewhere below it is not nested:
/// the card folder lands next to it, not inside it.
#[test]
fn a_destination_above_the_source_is_allowed() {
    let f = fixture();
    let dump = f.d1.join("dump");
    fs::create_dir(&dump).unwrap();
    let src = dump.join("A001");
    fs::rename(&f.src, &src).unwrap();
    let s = JobSpec::new(&src, vec![f.d1.clone(), f.d2.clone()]);
    let r = wrangle_core::run(&s, &mut |_| {}).expect("not refused");
    assert_ne!(r.outcome, Outcome::Failed);
    assert!(f.d1.join("A001/zero.bin").exists());
}

/// macOS firmlinks: `/System/Volumes/Data/<path>` is the same folder as
/// `<path>`, and canonicalize keeps both. Identity catches it.
#[cfg(target_os = "macos")]
#[test]
fn one_folder_under_two_paths_is_a_duplicate_destination() {
    let f = fixture();
    let real = fs::canonicalize(&f.d1).unwrap();
    let other = Path::new("/System/Volumes/Data").join(real.strip_prefix("/").unwrap());
    if !other.is_dir() {
        return; // no firmlink for this temp folder
    }
    let s = JobSpec::new(&f.src, vec![real, other]);
    assert!(matches!(
        wrangle_core::run(&s, &mut |_| {}),
        Err(JobError::Preflight(PreflightError::DuplicateDestination(_)))
    ));
}
