//! Step 7: catalogue search, "already offloaded" guard, token subfolders
//! and preview (plan §1.3, §4, §5.5).

use std::fs;
use std::path::PathBuf;
use wrangle_core::journal::Journal;
use wrangle_core::{Event, JobError, JobSpec, Outcome, PreflightError, RunOptions, Warning};

struct Fixture {
    _dir: tempfile::TempDir,
    src: PathBuf,
    d1: PathBuf,
    d2: PathBuf,
    journal: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("A003");
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    fs::write(
        src.join("CLIPS/A003C012_261203_R1AB.MOV"),
        vec![7u8; 100_000],
    )
    .unwrap();
    fs::write(
        src.join("CLIPS/A003C013_261203_R1AB.MOV"),
        vec![9u8; 50_000],
    )
    .unwrap();
    let d1 = base.join("RAID");
    let d2 = base.join("SHUTTLE");
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    Fixture {
        journal: base.join("j/wrangle.db"),
        _dir: dir,
        src,
        d1,
        d2,
    }
}

#[test]
fn find_lists_every_copy_and_survives_reopen() {
    let f = fixture();
    {
        let mut j = Journal::open(&f.journal).unwrap();
        let spec = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
        let r = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();
        assert_eq!(r.outcome, Outcome::Verified);
    }
    let j = Journal::open(&f.journal).unwrap();
    let hits = j.find("a003c012", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let h = &hits[0];
    assert_eq!(h.path.replace('\\', "/"), "CLIPS/A003C012_261203_R1AB.MOV");
    assert_eq!(h.size, 100_000);
    assert!(h.hashes[0].starts_with("xxh64:"));
    assert_eq!(h.copies.len(), 2);
    assert!(h.copies.iter().all(|c| c.state == "verified"));
    assert!(h.copies[0].root.contains("RAID"));
    assert!(!h.copies[0].devices.is_empty(), "drive identity recorded");

    // Patterns, case-insensitive; LIKE metacharacters are literal.
    assert_eq!(j.find("*C01?_*", 10).unwrap().len(), 2);
    // Without a folder, a pattern matches the file name in any folder.
    assert_eq!(j.find("A003C01?_*.MOV", 10).unwrap().len(), 2);
    assert_eq!(j.find("CLIPS/A003C012*", 10).unwrap().len(), 1);
    assert_eq!(j.find("A003C012", 10).unwrap().len(), 1);
    assert_eq!(j.find("A003C0%", 10).unwrap().len(), 0);
    assert_eq!(j.find("nothing", 10).unwrap().len(), 0);
    assert_eq!(j.find("MOV", 1).unwrap().len(), 1, "limit applies to files");
}

#[test]
fn same_card_twice_warns_already_offloaded() {
    let f = fixture();
    let mut j = Journal::open(&f.journal).unwrap();
    let spec = JobSpec::new(&f.src, vec![f.d1.clone()]);
    let first = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();
    assert!(!first
        .warnings
        .iter()
        .any(|w| matches!(w, Warning::AlreadyOffloaded { .. })));

    let mut seen = Vec::new();
    let spec = JobSpec::new(&f.src, vec![f.d2.clone()]);
    let second = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |e| {
        if let Event::Warning { warning } = e {
            seen.push(warning.clone());
        }
    })
    .unwrap();
    let w = second
        .warnings
        .iter()
        .find_map(|w| match w {
            Warning::AlreadyOffloaded { jobs } => Some(jobs.clone()),
            _ => None,
        })
        .expect("warned");
    assert_eq!(w, vec![first.job_id.clone()]);
    assert!(seen
        .iter()
        .any(|w| matches!(w, Warning::AlreadyOffloaded { .. })));
}

#[test]
fn subfolder_is_created_and_reported() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    let mut spec = JobSpec::new(&f.src, vec![f.d1.clone()]);
    spec.subfolder = PathBuf::from("NightShoot/20261203_Day03/A");
    spec.tokens.insert("production".into(), "NightShoot".into());
    let r = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    let root = f.d1.join("NightShoot/20261203_Day03/A/A003");
    assert_eq!(r.destinations[0].root, root);
    assert!(root.join("CLIPS/A003C012_261203_R1AB.MOV").is_file());
    assert!(root.join("ascmhl").is_dir());
    assert_eq!(r.tokens["production"], "NightShoot");
    assert!(r.finished_unix >= r.created_unix && r.created_unix > 0);
}

#[test]
fn bad_subfolder_is_refused() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    for bad in ["../escape", "/abs"] {
        let mut spec = JobSpec::new(&f.src, vec![f.d1.clone()]);
        spec.subfolder = PathBuf::from(bad);
        let r = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {});
        assert!(
            matches!(r, Err(JobError::Preflight(PreflightError::BadSubfolder(_)))),
            "{bad}: {r:?}"
        );
    }
}

#[test]
fn preview_writes_nothing() {
    let f = fixture();
    let j = Journal::in_memory().unwrap();
    let mut spec = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
    spec.subfolder = PathBuf::from("Day03");
    let p = wrangle_core::preview(&spec, &j, &RunOptions::default(), &mut |_| {}).unwrap();
    assert_eq!(p.files, 2);
    assert_eq!(p.bytes, 150_000);
    assert_eq!(p.roots[0], f.d1.join("Day03/A003"));
    assert!(
        fs::read_dir(&f.d1).unwrap().next().is_none(),
        "nothing written"
    );
    assert!(
        fs::read_dir(&f.d2).unwrap().next().is_none(),
        "nothing written"
    );
}
