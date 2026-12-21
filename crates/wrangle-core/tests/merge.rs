//! Existing destination folders (plan §5.1, §3.3): merge with duplicate
//! detection by uncached re-hash, `suffix`, `fail`. A file that is already
//! there is never trusted on name/size/mtime, never overwritten and never
//! deleted.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::{
    verify_folder, DestStatus, ExistingFolder, JobError, JobReport, JobSpec, Outcome,
    PreflightError, RunOptions, Warning,
};
use wrangle_io::{DeviceSet, PhysicalDevice};

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    src: PathBuf,
    d1: PathBuf,
    d2: PathBuf,
}

const CLIPS: [&str; 3] = ["CLIPS/B001C001.MOV", "CLIPS/B001C002.MOV", "B001.XML"];

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 29 + seed as usize) % 241) as u8)
        .collect()
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("B001");
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    for (i, c) in CLIPS.iter().enumerate() {
        fs::write(src.join(c), pattern(200_000 + i * 1111, i as u8)).unwrap();
    }
    let (d1, d2) = (base.join("SSD_1"), base.join("SSD_2"));
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    Fixture {
        _dir: dir,
        base,
        src,
        d1,
        d2,
    }
}

/// Real I/O; each top-level folder is its own drive; counts file creations.
struct Drives {
    base: PathBuf,
    created: AtomicU32,
}

impl Io for Drives {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn ReadFile>> {
        RealIo.open_read(p)
    }
    fn create_new(&self, p: &Path) -> io::Result<Box<dyn WriteFile>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        RealIo.create_new(p)
    }
    fn rename_noreplace(&self, a: &Path, b: &Path) -> io::Result<()> {
        RealIo.rename_noreplace(a, b)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        RealIo.sync_dir(d)
    }
    fn devices(&self, p: &Path) -> io::Result<DeviceSet> {
        let p = fs::canonicalize(p)?;
        let id = p
            .strip_prefix(&self.base)
            .ok()
            .and_then(|r| r.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok([PhysicalDevice::Disk {
            id: format!("serial:{id}"),
            bsd_or_kernel_name: id,
            rotational: None,
            removable: None,
        }]
        .into_iter()
        .collect())
    }
}

fn run(f: &Fixture, j: &mut Journal, spec: &JobSpec) -> (Result<JobReport, JobError>, u32) {
    let io = Arc::new(Drives {
        base: f.base.clone(),
        created: AtomicU32::new(0),
    });
    let opts = RunOptions {
        io: io.clone(),
        ..RunOptions::default()
    };
    let r = wrangle_core::start(spec, j, &opts, &mut |_| {});
    (r, io.created.load(Ordering::SeqCst))
}

fn spec(f: &Fixture) -> JobSpec {
    JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()])
}

fn assert_mhl_clean(root: &Path) {
    let v = verify_folder(root, |_| {}).unwrap();
    assert!(
        v.missing.is_empty()
            && v.hash_mismatches.is_empty()
            && v.size_mismatches.is_empty()
            && v.read_errors.is_empty()
            && v.chain_issues.is_empty(),
        "{v:#?}"
    );
}

#[test]
fn same_card_again_rehashes_and_writes_nothing() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    let (first, created) = run(&f, &mut j, &spec(&f));
    let first = first.unwrap();
    assert_eq!(first.outcome, Outcome::Verified);
    assert_eq!(created, 6);

    let (again, created) = run(&f, &mut j, &spec(&f));
    let again = again.unwrap();
    assert_eq!(again.outcome, Outcome::Verified, "{:#?}", again.files);
    assert_eq!(created, 0, "nothing written again");
    assert!(again.safe_to_format.safe, "{:?}", again.safe_to_format);
    assert!(again
        .files
        .iter()
        .flat_map(|x| &x.destinations)
        .all(|d| d.already_present && d.status == DestStatus::Verified));
    assert!(again.warnings.iter().any(|w| matches!(
        w,
        Warning::Merging {
            existing_files: 3,
            ..
        }
    )));
    // A second generation continues the history and still verifies.
    for d in [&f.d1, &f.d2] {
        let root = d.join("B001");
        assert!(root.join("ascmhl").read_dir().unwrap().count() >= 3);
        assert_mhl_clean(&root);
    }
}

#[test]
fn card_with_new_clips_copies_only_the_new_ones() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    run(&f, &mut j, &spec(&f)).0.unwrap();
    fs::write(f.src.join("CLIPS/B001C003.MOV"), pattern(150_000, 9)).unwrap();

    let (r, created) = run(&f, &mut j, &spec(&f));
    let r = r.unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(created, 2, "only the new clip, on both drives");
    let new = r
        .files
        .iter()
        .find(|x| x.path.ends_with("C003.MOV"))
        .unwrap();
    assert!(new.destinations.iter().all(|d| !d.already_present));
    for d in [&f.d1, &f.d2] {
        assert_eq!(
            fs::read(d.join("B001/CLIPS/B001C003.MOV")).unwrap(),
            pattern(150_000, 9)
        );
        assert_mhl_clean(&d.join("B001"));
    }
}

#[test]
fn a_different_file_with_the_same_name_is_never_overwritten() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    // Someone else's file (same name and size, different bytes) on SSD_1.
    let theirs = f.d1.join("B001/CLIPS/B001C002.MOV");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    let mut other = pattern(201_111, 1);
    other[5] ^= 0xff;
    fs::write(&theirs, &other).unwrap();

    let (r, _) = run(&f, &mut j, &spec(&f));
    let r = r.unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    assert!(!r.safe_to_format.safe);
    let file = r
        .files
        .iter()
        .find(|x| x.path.ends_with("C002.MOV"))
        .unwrap();
    match &file.destinations[0].status {
        DestStatus::Failed(e) => assert!(e.contains("left untouched"), "{e}"),
        s => panic!("{s:?}"),
    }
    assert!(file.source_error.is_none(), "not blamed on the source");
    assert_eq!(file.destinations[1].status, DestStatus::Verified);
    assert_eq!(fs::read(&theirs).unwrap(), other, "untouched");
    assert!(r.destinations[0].mhl.is_empty(), "no MHL over a bad folder");

    // Move it away and resume: now it is copied and verified.
    fs::rename(&theirs, f.base.join("moved.MOV")).unwrap();
    let opts = RunOptions {
        io: Arc::new(Drives {
            base: f.base.clone(),
            created: AtomicU32::new(0),
        }),
        ..RunOptions::default()
    };
    let r2 = wrangle_core::resume(&r.job_id, &mut j, &opts, &mut |_| {}).unwrap();
    assert_eq!(r2.outcome, Outcome::Verified, "{:#?}", r2.files);
    assert_eq!(
        fs::read(&theirs).unwrap(),
        fs::read(f.src.join(CLIPS[1])).unwrap()
    );
}

#[test]
fn suffix_policy_uses_a_new_folder() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    run(&f, &mut j, &spec(&f)).0.unwrap();
    let mut s = spec(&f);
    s.existing = ExistingFolder::Suffix;
    let (r, created) = run(&f, &mut j, &s);
    let r = r.unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(created, 6);
    assert_eq!(r.destinations[0].root, f.d1.join("B001_2"));
    assert_mhl_clean(&f.d1.join("B001_2"));
}

#[test]
fn fail_policy_refuses() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    run(&f, &mut j, &spec(&f)).0.unwrap();
    let mut s = spec(&f);
    s.existing = ExistingFolder::Fail;
    let (r, _) = run(&f, &mut j, &s);
    assert!(matches!(
        r,
        Err(JobError::Preflight(PreflightError::TargetExists(_)))
    ));
}

#[test]
fn a_folder_where_the_card_has_a_file_is_refused() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    fs::create_dir_all(f.d2.join("B001/B001.XML")).unwrap();
    let (r, created) = run(&f, &mut j, &spec(&f));
    assert!(
        matches!(
            r,
            Err(JobError::Preflight(PreflightError::MergeConflict { .. }))
        ),
        "{r:?}"
    );
    assert_eq!(created, 0);
}

#[test]
fn a_named_card_lands_in_that_folder_and_merges_there_again() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    let mut s = spec(&f);
    s.card_name = Some("A001".into());
    let r = run(&f, &mut j, &s).0.unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(r.card_name.as_deref(), Some("A001"));
    for d in [&f.d1, &f.d2] {
        assert!(!d.join("B001").exists());
        assert_mhl_clean(&d.join("A001"));
    }
    let (again, created) = run(&f, &mut j, &s);
    assert_eq!(again.unwrap().outcome, Outcome::Verified);
    assert_eq!(created, 0, "found its own earlier copy");

    s.card_name = Some("../A001".into());
    let e = run(&f, &mut j, &s).0.unwrap_err();
    assert!(e.to_string().contains("bad card name"), "{e}");
}

fn selection(f: &Fixture, only: &[&str]) -> JobSpec {
    let mut s = spec(f);
    s.selection = only.iter().map(PathBuf::from).collect();
    s
}

#[test]
fn a_selection_copies_only_those_files_and_is_never_safe() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    let (r, created) = run(&f, &mut j, &selection(&f, &[CLIPS[1]]));
    let r = r.unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(created, 2, "one file, two drives");
    assert_eq!(r.selection, [CLIPS[1]]);
    assert_eq!(r.safe_to_format.counted_copies, 2);
    assert!(!r.safe_to_format.safe);
    assert_eq!(r.safe_to_format.reasons.len(), 1, "{:?}", r.safe_to_format);
    assert!(r.safe_to_format.reasons[0].contains("not the whole card"));
    let root = f.d1.join("B001");
    assert_eq!(
        fs::read(root.join(CLIPS[1])).unwrap(),
        fs::read(f.src.join(CLIPS[1])).unwrap()
    );
    assert!(!root.join(CLIPS[0]).exists() && !root.join(CLIPS[2]).exists());
    assert_mhl_clean(&root);

    // Everything selected is still a selection.
    let (r, _) = run(
        &f,
        &mut j,
        &selection(&f, &["CLIPS", "CLIPS/B001C001.MOV", "B001.XML"]),
    );
    let r = r.unwrap();
    assert_eq!(
        r.files.len(),
        3,
        "a file inside a selected folder counts once"
    );
    assert!(!r.safe_to_format.safe);
    assert!(
        !r.warnings
            .iter()
            .any(|w| matches!(w, Warning::AlreadyOffloaded { .. })),
        "another selection is another job"
    );
}

#[test]
fn selections_and_then_the_whole_card_merge_into_one_folder() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    for c in [CLIPS[0], CLIPS[2]] {
        let (r, created) = run(&f, &mut j, &selection(&f, &[c]));
        assert_eq!(r.unwrap().outcome, Outcome::Verified);
        assert_eq!(created, 2);
        assert_mhl_clean(&f.d1.join("B001"));
    }
    let (r, created) = run(&f, &mut j, &spec(&f));
    let r = r.unwrap();
    assert_eq!(created, 2, "only the clip that was missing");
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format);
    assert_mhl_clean(&f.d1.join("B001"));

    // One clip again, into the complete folder.
    let (r, created) = run(&f, &mut j, &selection(&f, &[CLIPS[0]]));
    assert_eq!(r.unwrap().outcome, Outcome::Verified);
    assert_eq!(created, 0);
    assert_mhl_clean(&f.d1.join("B001"));
}

#[test]
fn a_selection_never_goes_into_another_cards_folder() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    for (name, size) in [("CLIPS/OTHER.MOV", 10), (CLIPS[1], 10)] {
        let other = f.d1.join("B001").join(name);
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, pattern(size, 7)).unwrap();
        let (r, created) = run(&f, &mut j, &selection(&f, &[CLIPS[0]]));
        assert!(
            matches!(
                r,
                Err(JobError::Preflight(PreflightError::MergeConflict { .. }))
            ),
            "{name}"
        );
        assert_eq!(created, 0);
        fs::remove_file(other).unwrap();
    }
}

#[test]
fn a_selection_must_be_plain_paths_that_exist_on_the_card() {
    let f = fixture();
    fs::write(f.base.join("secret.txt"), b"x").unwrap();
    fs::write(f.src.join(".DS_Store"), b"x").unwrap();
    let mut j = Journal::in_memory().unwrap();
    let outside = f.base.join("secret.txt").display().to_string();
    #[cfg_attr(windows, allow(unused_mut))]
    let mut bad = vec![
        "../secret.txt",
        "",
        ".",
        "CLIPS/NOPE.MOV",
        ".DS_Store",
        &outside,
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&f.base, f.src.join("LINK")).unwrap();
        bad.extend(["LINK", "LINK/secret.txt"]);
    }
    for b in bad {
        let (r, _) = run(&f, &mut j, &selection(&f, &[CLIPS[0], b]));
        assert!(
            matches!(r, Err(JobError::Preflight(PreflightError::Scan(_)))),
            "{b:?}"
        );
    }
    assert!(!f.d1.join("B001").exists(), "nothing written");
}

/// The card carries an MHL history (written by an offload to it).
#[test]
fn selected_files_are_checked_against_the_cards_history() {
    let f = fixture();
    let mut j = Journal::in_memory().unwrap();
    run(&f, &mut j, &spec(&f)).0.unwrap();
    // The copy on SSD_1 is now the source, with its history.
    let mut g = fixture();
    g.src = g.base.join("SHUTTLE");
    fs::rename(f.d1.join("B001"), &g.src).unwrap();
    let mut only = selection(&g, &[CLIPS[0]]);
    only.card_name = Some("B001".into());
    let (r, _) = run(&g, &mut j, &only);
    let r = r.unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert_eq!(r.source_histories, ["."]);
    assert!(
        !r.warnings
            .iter()
            .any(|w| matches!(w, Warning::MissingFromHistory { .. })),
        "the other files were left out on purpose"
    );
    assert_mhl_clean(&g.d1.join("B001"));

    // The folder now has its own history: the card's can't replace it.
    let mut all = spec(&g);
    all.card_name = Some("B001".into());
    match run(&g, &mut j, &all).0 {
        Err(JobError::Preflight(PreflightError::MergeConflict { reason, .. })) => {
            assert!(reason.contains("history of its own"), "{reason}")
        }
        r => panic!("{r:?}"),
    }

    // A clip that no longer matches the recorded hash fails.
    let clip = g.src.join(CLIPS[1]);
    let mut b = fs::read(&clip).unwrap();
    b[5] ^= 1;
    fs::write(&clip, b).unwrap();
    let mut only = selection(&g, &[CLIPS[1]]);
    only.card_name = Some("NEW".into());
    let r = run(&g, &mut j, &only).0.unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
}
