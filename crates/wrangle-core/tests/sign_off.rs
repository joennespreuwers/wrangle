//! SAFE TO FORMAT with drives that report no identity (plan §3.7): they
//! count as one device, unless someone signs off with their initials that
//! they are separate. The sign-off is recorded and never overrides a drive
//! positively identified as shared, or a failure.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wrangle_core::io::{Io, ReadFile, RealIo, WriteFile};
use wrangle_core::journal::Journal;
use wrangle_core::{JobReport, JobSpec, Outcome, RunOptions};
use wrangle_io::{DeviceSet, PhysicalDevice};

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    src: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("C001");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("C001C001.MXF"), vec![3u8; 70_000]).unwrap();
    for d in ["USB_1", "USB_2", "SSD_1", "SSD_2", "IMG_1"] {
        fs::create_dir(base.join(d)).unwrap();
    }
    Fixture {
        _dir: dir,
        base,
        src,
    }
}

/// `USB_*` folders report no identity; `SSD_*` are the same known disk;
/// `IMG_*` are disk images that can't be traced to a drive.
struct Drives {
    base: PathBuf,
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
        let dev = if top.starts_with("USB") {
            PhysicalDevice::Unknown {
                hint: "bridge reports no serial".into(),
            }
        } else if top.starts_with("IMG") {
            PhysicalDevice::VirtualDisk {
                hint: "image file not found".into(),
            }
        } else {
            let id = if top.starts_with("SSD") { "SSD" } else { &top };
            PhysicalDevice::Disk {
                id: format!("serial:{id}"),
                bsd_or_kernel_name: id.into(),
                rotational: None,
                removable: None,
            }
        };
        Ok([dev].into_iter().collect())
    }
}

fn run(f: &Fixture, dests: [&str; 2], sign_off: Option<&str>) -> JobReport {
    let mut spec = JobSpec::new(&f.src, dests.iter().map(|d| f.base.join(d)).collect());
    spec.unknown_devices_sign_off = sign_off.map(String::from);
    let opts = RunOptions {
        io: Arc::new(Drives {
            base: f.base.clone(),
        }),
        ..RunOptions::default()
    };
    let mut j = Journal::in_memory().unwrap();
    wrangle_core::start(&spec, &mut j, &opts, &mut |_| {}).unwrap()
}

#[test]
fn unknown_drives_count_as_one_without_a_sign_off() {
    let f = fixture();
    let r = run(&f, ["USB_1", "USB_2"], None);
    assert_eq!(r.outcome, Outcome::Verified);
    let s = &r.safe_to_format;
    assert!(!s.safe);
    assert_eq!(s.counted_copies, 1);
    assert!(
        s.reasons
            .iter()
            .any(|x| x.contains("--unknown-drives-are-separate")),
        "{:?}",
        s.reasons
    );
    assert!(s.unknown_devices_sign_off.is_none());
}

#[test]
fn sign_off_counts_unknown_drives_and_is_recorded() {
    let f = fixture();
    let r = run(&f, ["USB_1", "USB_2"], Some("JS"));
    let s = &r.safe_to_format;
    assert!(s.safe, "{:?}", s.reasons);
    assert_eq!(s.counted_copies, 2);
    assert_eq!(s.unknown_devices_sign_off.as_deref(), Some("JS"));
    assert_eq!(
        s.counted_on_sign_off.len(),
        1,
        "{:?}",
        s.counted_on_sign_off
    );

    // Persisted: a resumed or re-reported job keeps the sign-off.
    let mut j = Journal::in_memory().unwrap();
    let mut spec = JobSpec::new(&f.src, vec![f.base.join("USB_1").join("again")]);
    fs::create_dir(f.base.join("USB_1/again")).unwrap();
    spec.unknown_devices_sign_off = Some("JS".into());
    let opts = RunOptions {
        io: Arc::new(Drives {
            base: f.base.clone(),
        }),
        ..RunOptions::default()
    };
    let r = wrangle_core::start(&spec, &mut j, &opts, &mut |_| {}).unwrap();
    let loaded = j.load(&r.job_id).unwrap().unwrap();
    assert_eq!(
        loaded.job.options.unknown_devices_sign_off.as_deref(),
        Some("JS")
    );
}

#[test]
fn sign_off_never_overrides_a_known_shared_drive() {
    let f = fixture();
    let r = run(&f, ["SSD_1", "SSD_2"], Some("JS"));
    let s = &r.safe_to_format;
    assert!(!s.safe);
    assert_eq!(s.counted_copies, 1);
    assert!(s.counted_on_sign_off.is_empty());
}

#[test]
fn sign_off_never_overrides_a_failure() {
    let f = fixture();
    let mut spec = JobSpec::new(&f.src, vec![f.base.join("USB_1"), f.base.join("USB_2")]);
    spec.unknown_devices_sign_off = Some("JS".into());
    spec.mode = wrangle_core::VerifyMode::Inline;
    let opts = RunOptions {
        io: Arc::new(Drives {
            base: f.base.clone(),
        }),
        ..RunOptions::default()
    };
    let mut j = Journal::in_memory().unwrap();
    let r = wrangle_core::start(&spec, &mut j, &opts, &mut |_| {}).unwrap();
    assert!(
        !r.safe_to_format.safe,
        "inline is never safe, sign-off or not"
    );
}

#[test]
fn an_untraceable_disk_image_is_no_second_copy_even_next_to_a_known_drive() {
    let f = fixture();
    let r = run(&f, ["SSD_1", "IMG_1"], None);
    assert_eq!(r.outcome, Outcome::Verified);
    let s = &r.safe_to_format;
    assert!(!s.safe, "the image can be a file on that same drive");
    assert!(
        s.reasons
            .iter()
            .any(|x| x.contains("--unknown-drives-are-separate")),
        "{:?}",
        s.reasons
    );

    let r = run(&f, ["SSD_2", "IMG_1"], Some("JS"));
    let s = &r.safe_to_format;
    assert!(s.safe, "{:?}", s.reasons);
    assert_eq!(s.counted_on_sign_off.len(), 1);
}
