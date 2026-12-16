//! Filesystem and device-identity edge cases found in review (Priya).
//!
//! fail on 0.3.0; run them with `cargo test -p wrangle-core --test fs_edges
//! -- --include-ignored`. The others pin behaviour that held up.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::names::{check_name, find_collisions, FsFamily};
use wrangle_core::{JobError, JobReport, JobSpec, Outcome, PreflightError, RunOptions};
use wrangle_io::{DeviceSet, FsType, PhysicalDevice};

// ---------------------------------------------------------------------------
// Pure name rules
// ---------------------------------------------------------------------------

/// Pairs that APFS (case-insensitive) and/or exFAT on macOS 26 treat as ONE
/// name (measured with O_EXCL on hdiutil images), but that `find_collisions`
/// does not report: Rust's `to_lowercase` is not Unicode case folding.
const FOLDED_BY_APFS: &[(&str, &str)] = &[
    ("Straße.mov", "Strasse.mov"),
    ("ας.xml", "ασ.xml"), // also exFAT
    ("ﬁlm.mov", "film.mov"),
    ("µ.mov", "μ.mov"),
    ("ſ.mov", "s.mov"),
    ("ϐ.mov", "β.mov"),
];

#[test]
fn collisions_use_full_unicode_case_folding() {
    for (a, b) in FOLDED_BY_APFS {
        let paths = vec![PathBuf::from(a), PathBuf::from(b)];
        assert_eq!(
            find_collisions(&paths, true).len(),
            1,
            "{a} / {b} are one name on APFS"
        );
    }
}

#[test]
fn folders_that_fold_together_are_reported() {
    let paths = vec![
        PathBuf::from("Straße/A001.mov"),
        PathBuf::from("Strasse/B001.mov"),
    ];
    let c = find_collisions(&paths, true);
    assert_eq!(c.len(), 1, "{c:?}");
    assert!(c[0].entries.iter().all(|e| e.is_dir));
}

#[test]
fn apfs_name_limit_is_utf16_units_not_bytes() {
    // All of these were created on an APFS volume (macOS 26.5).
    for name in [
        "é".repeat(128),         // 256 bytes
        "漢".repeat(255),        // 765 bytes
        "\u{1F3AC}".repeat(127), // 508 bytes, 254 UTF-16 units
    ] {
        assert_eq!(
            check_name(name.as_ref(), FsFamily::Apfs),
            Ok(()),
            "{} bytes",
            name.len()
        );
    }
    // And this one was refused (256 UTF-16 units).
    assert!(check_name("\u{1F3AC}".repeat(128).as_ref(), FsFamily::Apfs).is_err());
}

#[test]
fn hfs_limit_counts_decomposed_units() {
    // Measured: 85 × U+01D8 (255 NFD units) fits on HFS+, 86 does not.
    assert_eq!(
        check_name("\u{1D8}".repeat(85).as_ref(), FsFamily::HfsPlus),
        Ok(())
    );
    assert!(check_name("\u{1D8}".repeat(86).as_ref(), FsFamily::HfsPlus).is_err());
}

// ---------------------------------------------------------------------------
// End to end, with a fake Io for file system type and device identity
// ---------------------------------------------------------------------------

/// Real files; `fs` is reported as the destination file system; devices
/// come from the first folder name under `base`: `KNOWN*` are one disk
/// each (named after the folder), `UNK*` report no identity, anything else
/// (the source) is a card reader.
struct Fake {
    base: PathBuf,
    fs: FsType,
}

impl Io for Fake {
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
    fn filesystem(&self, _p: &Path) -> io::Result<FsType> {
        Ok(self.fs.clone())
    }
    fn devices(&self, p: &Path) -> io::Result<DeviceSet> {
        let p = fs::canonicalize(p)?;
        let top = p
            .strip_prefix(&self.base)
            .ok()
            .and_then(|r| r.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let dev = if top.starts_with("UNK") {
            PhysicalDevice::Unknown {
                hint: "no identity".into(),
            }
        } else {
            let id = if top.starts_with("KNOWN") {
                top
            } else {
                "card".into()
            };
            PhysicalDevice::Disk {
                id: format!("serial:{id}"),
                bsd_or_kernel_name: id,
                rotational: None,
                removable: None,
            }
        };
        Ok([dev].into_iter().collect())
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    base: PathBuf,
}

fn fx(src_name: &str, file: &str) -> (Fx, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("CARDS").join(src_name);
    fs::create_dir_all(src.join("CLIP")).unwrap();
    fs::write(src.join("CLIP").join(file), vec![7u8; 9_000]).unwrap();
    for d in ["KNOWN_A", "KNOWN_B", "UNK_1"] {
        fs::create_dir(base.join(d)).unwrap();
    }
    (Fx { _dir: dir, base }, src)
}

fn run(f: &Fx, src: &Path, dests: &[&str], fs: FsType) -> Result<JobReport, JobError> {
    let spec = JobSpec::new(src, dests.iter().map(|d| f.base.join(d)).collect());
    let opts = RunOptions {
        io: Arc::new(Fake {
            base: f.base.clone(),
            fs,
        }),
        ..RunOptions::default()
    };
    let mut j = Journal::in_memory().unwrap();
    wrangle_core::start(&spec, &mut j, &opts, &mut |_| {})
}

#[test]
fn two_known_drives_count_twice() {
    let (f, src) = fx("A001", "A001C001.MXF");
    let r = run(&f, &src, &["KNOWN_A", "KNOWN_B"], FsType::Apfs).unwrap();
    assert!(r.safe_to_format.safe, "{:?}", r.safe_to_format.reasons);
}

#[test]
fn an_unknown_drive_is_no_second_copy_next_to_a_known_drive() {
    // The unknown drive may well be KNOWN_A (a ZFS/mergerfs/overlay/FUSE
    // volume on the same disk, say). Disk images that can't be traced are
    // already treated this way; plain unknowns are not.
    let (f, src) = fx("A001", "A001C001.MXF");
    let r = run(&f, &src, &["KNOWN_A", "UNK_1"], FsType::Apfs).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    assert!(
        !r.safe_to_format.safe,
        "counted {} copies without a sign-off",
        r.safe_to_format.counted_copies
    );
}

#[test]
fn a_name_that_passes_preflight_can_be_written() {
    let long = format!("{}.MOV", "A".repeat(246)); // 250 bytes: fits everywhere
    let (f, src) = fx("A001", &long);
    match run(&f, &src, &["KNOWN_A", "KNOWN_B"], FsType::Apfs) {
        Err(JobError::Preflight(PreflightError::IllegalNames { .. })) => {} // also fine
        Err(e) => panic!("{e}"),
        Ok(r) => assert_eq!(
            r.outcome,
            Outcome::Verified,
            "{:?}",
            r.safe_to_format.reasons
        ),
    }
}

#[test]
// Windows itself refuses to create these folders, so no card there has them.
#[cfg_attr(windows, ignore = "Windows cannot create these folder names")]
fn the_source_folder_name_is_checked_on_exfat() {
    for bad in ["CON", "AUX.mov", "A001.", "A:01"] {
        let (f, src) = fx(bad, "A001C001.MXF");
        let r = run(&f, &src, &["KNOWN_A", "KNOWN_B"], FsType::Exfat);
        assert!(
            matches!(
                r,
                Err(JobError::Preflight(
                    PreflightError::IllegalNames { .. } | PreflightError::BadCardName(_)
                ))
            ),
            "{bad:?} became a folder on exFAT: {:?}",
            r.as_ref().map(|r| r.outcome)
        );
    }
}

#[test]
fn a_card_name_given_with_name_is_checked_on_exfat() {
    let (f, src) = fx("A001", "A001C001.MXF");
    let mut spec = JobSpec::new(&src, vec![f.base.join("KNOWN_A")]);
    spec.card_name = Some("CON".into());
    let opts = RunOptions {
        io: Arc::new(Fake {
            base: f.base.clone(),
            fs: FsType::Exfat,
        }),
        ..RunOptions::default()
    };
    let mut j = Journal::in_memory().unwrap();
    let r = wrangle_core::start(&spec, &mut j, &opts, &mut |_| {});
    assert!(matches!(r, Err(JobError::Preflight(_))));
}
