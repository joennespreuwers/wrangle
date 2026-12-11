//! Step 6 integration: ASC MHL on every destination, MHL awareness (hero
//! checksum) on the source, multi-hash, legacy MHL 1.1, name/size preflight
//! and the SAFE TO FORMAT rule (plan §3.3, §3.7, §3.8, §5.1).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::{
    verify_folder, verify_folder_until, JobError, JobReport, JobSpec, Outcome, PreflightError,
    RunOptions, VerifyMode,
};
use wrangle_hash::HashAlgo;
use wrangle_io::{DeviceSet, FsType, PhysicalDevice};
use wrangle_mhl::{CreatorInfo, HashAction, HashList, HashValue, History, MediaHash, ProcessType};

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    src: PathBuf,
    d1: PathBuf,
    d2: PathBuf,
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 31 + seed as usize) % 253) as u8)
        .collect()
}

const CLIPS: [&str; 3] = ["CLIPS/A003C001.MOV", "CLIPS/A003C002.MOV", "A003.XML"];

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("A003");
    let d1 = base.join("SSD_1");
    let d2 = base.join("SSD_2");
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    for (i, c) in CLIPS.iter().enumerate() {
        fs::write(src.join(c), pattern(300_000 + i * 777, i as u8)).unwrap();
    }
    Fixture {
        _dir: dir,
        base,
        src,
        d1,
        d2,
    }
}

/// Real I/O, but each top-level folder of the fixture is its own "drive"
/// (or all on one, with `one_drive`), and the filesystem can be faked.
struct Drives {
    base: PathBuf,
    one_drive: bool,
    fs: Option<FsType>,
}

impl Io for Drives {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn ReadFile>> {
        RealIo.open_read(p)
    }
    fn create_new(&self, p: &Path) -> io::Result<Box<dyn WriteFile>> {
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
        let top = p
            .strip_prefix(&self.base)
            .ok()
            .and_then(|r| r.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let id = if self.one_drive && top.starts_with("SSD") {
            "SSD".to_string()
        } else {
            top
        };
        Ok([PhysicalDevice::Disk {
            id: format!("serial:{id}"),
            bsd_or_kernel_name: id,
            rotational: None,
            removable: None,
        }]
        .into_iter()
        .collect())
    }
    fn filesystem(&self, p: &Path) -> io::Result<FsType> {
        match &self.fs {
            Some(f) => Ok(f.clone()),
            None => RealIo.filesystem(p),
        }
    }
}

fn opts(f: &Fixture, one_drive: bool, fs: Option<FsType>) -> RunOptions {
    RunOptions {
        io: Arc::new(Drives {
            base: f.base.clone(),
            one_drive,
            fs,
        }),
        ..RunOptions::default()
    }
}

fn spec(f: &Fixture) -> JobSpec {
    let mut s = JobSpec::new(&f.src, vec![f.d1.clone(), f.d2.clone()]);
    s.chunk_size = 64 << 10;
    s.buffers = 8;
    s
}

fn run(spec: &JobSpec, opts: &RunOptions) -> Result<JobReport, JobError> {
    let mut j = Journal::in_memory().unwrap();
    wrangle_core::start(spec, &mut j, opts, &mut |_| {})
}

fn md5_hex(p: &Path) -> String {
    HashAlgo::Md5.digest(&fs::read(p).unwrap()).to_mhl_string()
}

/// Seals the source the way a camera or an earlier tool would: an
/// `in-place` ASC MHL generation with MD5 only.
fn seal_source_md5(src: &Path) {
    let mut h = History::open(src).unwrap();
    let mut list = HashList::new(CreatorInfo::wrangle("test-camera"), ProcessType::InPlace);
    for c in CLIPS {
        let p = src.join(c);
        list.hashes.push(
            MediaHash::file(
                c,
                fs::metadata(&p).unwrap().len(),
                None,
                vec![HashValue::new("md5", md5_hex(&p)).with_action(HashAction::Original)],
            )
            .unwrap(),
        );
    }
    h.write_generation(list).unwrap();
}

#[test]
fn verified_job_writes_mhl_on_every_destination_and_is_safe_on_two_drives() {
    let f = fixture();
    let mut s = spec(&f);
    s.algos = vec![HashAlgo::Xxh64, HashAlgo::Md5];
    let r = run(&s, &opts(&f, false, None)).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format);
    assert_eq!(r.safe_to_format.counted_copies, 2);

    for d in [&f.d1, &f.d2] {
        let root = d.join("A003");
        let h = History::open(&root).unwrap();
        assert_eq!(h.generations().len(), 1);
        let g = &h.generations()[0].hash_list;
        assert_eq!(g.process, ProcessType::Transfer);
        assert!(g
            .creator_info
            .comment
            .as_deref()
            .unwrap()
            .contains("source re-read"));
        assert_eq!(g.hashes.len(), CLIPS.len());
        for c in CLIPS {
            let m = g.find(c).unwrap();
            assert_eq!(m.hash("md5").unwrap().value, md5_hex(&f.src.join(c)));
            assert!(m.hash("xxh64").is_some());
            assert_eq!(m.hash("md5").unwrap().action, Some(HashAction::Original));
        }
        // And the drive re-checks clean against its own MHL.
        let v = verify_folder(&root, |_| {}).unwrap();
        assert!(v.is_ok(), "{v}");
        assert_eq!(v.verified.len(), CLIPS.len());
    }
}

#[test]
fn two_destinations_on_one_drive_are_not_safe() {
    let f = fixture();
    let r = run(&spec(&f), &opts(&f, true, None)).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert!(!r.safe_to_format.safe);
    assert_eq!(r.safe_to_format.counted_copies, 1);
    assert!(r
        .safe_to_format
        .reasons
        .iter()
        .any(|x| x.contains("counts once")));
}

#[test]
fn one_copy_is_not_safe_by_default_but_is_with_copies_1() {
    let f = fixture();
    let mut s = JobSpec::new(&f.src, vec![f.d1.clone()]);
    let r = run(&s, &opts(&f, false, None)).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert!(!r.safe_to_format.safe);
    assert!(r
        .safe_to_format
        .reasons
        .iter()
        .any(|x| x.contains("2 needed")));

    let f = fixture();
    s = JobSpec::new(&f.src, vec![f.d1.clone()]);
    s.min_copies = 1;
    let r = run(&s, &opts(&f, false, None)).unwrap();
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format);
}

#[test]
fn inline_mode_is_never_safe_and_writes_no_mhl() {
    let f = fixture();
    let mut s = spec(&f);
    s.mode = VerifyMode::Inline;
    let r = run(&s, &opts(&f, false, None)).unwrap();
    assert_eq!(r.outcome, Outcome::CopiedUnverified);
    assert!(!r.safe_to_format.safe);
    assert!(r.destinations.iter().all(|d| d.mhl.is_empty()));
    assert!(!f.d1.join("A003/ascmhl").exists());
}

#[test]
fn source_history_is_checked_and_extended_with_md5() {
    let f = fixture();
    seal_source_md5(&f.src);
    // The job asks for xxh64 only; the card's history only has MD5.
    let r = run(&spec(&f), &opts(&f, false, None)).unwrap();
    assert_eq!(r.outcome, Outcome::Verified, "{:?}", r.files);
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format);
    assert_eq!(r.algos, vec![HashAlgo::Xxh64, HashAlgo::Md5]);
    assert_eq!(r.source_histories, vec![".".to_string()]);

    // The destination continues the card's history: generation 2 verifies
    // the original MD5 and adds xxh64.
    let h = History::open(f.d1.join("A003")).unwrap();
    assert_eq!(h.generations().len(), 2);
    for c in CLIPS {
        let rec = h.recorded_hashes(c);
        assert!(rec.iter().any(|x| x.is_original && x.format == "md5"));
        assert!(rec.iter().any(|x| x.generation == 2
            && x.format == "md5"
            && x.action == Some(HashAction::Verified)));
        assert!(rec.iter().any(|x| x.generation == 2 && x.format == "xxh64"));
    }
    assert!(h.chain_issues().is_empty());
    let v = verify_folder(&f.d1.join("A003"), |_| {}).unwrap();
    assert!(v.is_ok(), "{v}");
}

#[test]
fn card_that_no_longer_matches_its_history_fails_and_is_not_safe() {
    let f = fixture();
    seal_source_md5(&f.src);
    // Silent corruption on the card after it was sealed: same size.
    let p = f.src.join(CLIPS[0]);
    let mut b = fs::read(&p).unwrap();
    b[1234] ^= 0x10;
    fs::write(&p, b).unwrap();

    let r = run(&spec(&f), &opts(&f, false, None)).unwrap();
    assert_eq!(r.outcome, Outcome::Failed);
    assert!(!r.safe_to_format.safe);
    let bad = r
        .files
        .iter()
        .find(|x| x.path.ends_with("A003C001.MOV"))
        .unwrap();
    let e = bad.source_error.as_deref().unwrap();
    assert!(e.contains("MHL history") && e.contains("original"), "{e}");
    // No MHL vouches for a destination holding a bad file.
    assert!(r.destinations.iter().all(|d| d.mhl.is_empty()));
}

#[test]
fn legacy_mhl_is_written_alongside_and_ignored_by_ascmhl() {
    let f = fixture();
    let mut s = spec(&f);
    s.legacy_mhl = true;
    let r = run(&s, &opts(&f, false, None)).unwrap();
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format);
    let root = f.d1.join("A003");
    let legacy: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".mhl"))
        .collect();
    assert_eq!(legacy.len(), 1);
    let parsed = wrangle_mhl::legacy::parse_legacy(io::BufReader::new(
        fs::File::open(legacy[0].path()).unwrap(),
    ))
    .unwrap();
    assert_eq!(parsed.hashes.len(), CLIPS.len());
    assert!(r.destinations[0]
        .mhl
        .iter()
        .any(|m| m.ends_with(".mhl") && !m.starts_with("ascmhl")));
    // The ASC MHL history ignores the legacy file: verify stays clean.
    let v = verify_folder(&root, |_| {}).unwrap();
    assert!(v.is_ok(), "{v}");
}

#[test]
fn verify_folder_catches_later_corruption() {
    let f = fixture();
    run(&spec(&f), &opts(&f, false, None)).unwrap();
    let root = f.d2.join("A003");
    let p = root.join(CLIPS[1]);
    let mut b = fs::read(&p).unwrap();
    b[10] ^= 1;
    fs::write(&p, b).unwrap();
    let v = verify_folder(&root, |_| {}).unwrap();
    assert!(!v.is_ok());
    assert_eq!(v.hash_mismatches.len(), 1);
    assert_eq!(v.hash_mismatches[0].path, CLIPS[1]);
}

#[test]
fn a_stopped_verify_gives_up_inside_a_file_without_a_verdict() {
    let f = fixture();
    // Three 8 MiB reads, so the stop arrives in the middle of this file.
    fs::write(f.src.join("0BIG.MOV"), vec![7u8; 24 << 20]).unwrap();
    run(&spec(&f), &opts(&f, false, None)).unwrap();
    let root = f.d1.join("A003");

    let asked = std::cell::Cell::new(0);
    let mut started = Vec::new();
    let r = verify_folder_until(&root, |p| started.push(p.to_path_buf()), &|| {
        asked.set(asked.get() + 1);
        asked.get() > 2
    })
    .unwrap();
    assert!(r.is_none(), "a stopped verify must not give a verdict");
    assert_eq!(started, vec![root.join("0BIG.MOV")]);

    let r = verify_folder_until(&root, |_| {}, &|| false).unwrap();
    assert!(r.unwrap().is_ok());
}

#[test]
fn fat32_destination_refuses_files_over_4_gib() {
    let f = fixture();
    let big = f.src.join("CLIPS/BIG.MOV");
    fs::File::create(&big)
        .unwrap()
        .set_len(5 << 30) // sparse
        .unwrap();
    let r = run(&spec(&f), &opts(&f, false, Some(FsType::Fat)));
    match r {
        Err(JobError::Preflight(PreflightError::TooLarge { files, .. })) => {
            assert_eq!(files, vec![PathBuf::from("CLIPS/BIG.MOV")]);
        }
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert!(!f.d1.join("A003").exists());
}

#[cfg(unix)]
#[test]
fn names_illegal_on_the_destination_are_refused_before_writing() {
    let f = fixture();
    fs::write(f.src.join("CLIPS/take?1.wav"), b"x").unwrap();
    let r = run(&spec(&f), &opts(&f, false, Some(FsType::Exfat)));
    match r {
        Err(JobError::Preflight(PreflightError::IllegalNames { details, .. })) => {
            assert!(details.contains("take?1.wav"), "{details}");
        }
        other => panic!("expected IllegalNames, got {other:?}"),
    }
    assert!(!f.d1.join("A003").exists());
}

#[test]
fn a_card_name_the_destination_cannot_store_is_blamed_on_the_name() {
    let f = fixture();
    let mut s = spec(&f);
    s.card_name = Some("A001:B".into());
    match run(&s, &opts(&f, false, Some(FsType::Exfat))) {
        Err(JobError::Preflight(PreflightError::BadCardName(m))) => {
            assert!(m.contains("A001:B") && m.contains("contains ':'"), "{m}");
        }
        other => panic!("expected BadCardName, got {other:?}"),
    }
}
