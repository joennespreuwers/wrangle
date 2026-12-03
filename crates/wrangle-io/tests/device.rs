//! Physical device identity (plan §3.7).
//!
//! The always-on test checks that a folder and its subfolder are the same
//! device. The disk-image test (macOS, `hdiutil`, no root) checks that two
//! images are distinct devices from each other and from the boot disk; opt
//! in with `WRANGLE_DEVICE_TEST=1`.

use wrangle_io::{filesystem_type, physical_devices, same_physical};

#[test]
fn folder_and_subfolder_are_same_device() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("a/b");
    std::fs::create_dir_all(&sub).unwrap();
    let a = physical_devices(dir.path()).unwrap();
    let b = physical_devices(&sub).unwrap();
    eprintln!("temp dir: {a:?}");
    assert!(!a.is_empty());
    assert_eq!(a, b);
    assert!(same_physical(&a, &b));
    eprintln!("fs: {:?}", filesystem_type(dir.path()).unwrap());
    // On a developer machine the temp dir is on a real local disk.
    #[cfg(any(target_os = "macos", windows))]
    assert!(
        a.iter()
            .all(|d| matches!(d, wrangle_io::PhysicalDevice::Disk { .. })),
        "expected a local disk, got {a:?}"
    );
}

#[test]
fn missing_path_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(physical_devices(&dir.path().join("nope")).is_err());
    assert!(filesystem_type(&dir.path().join("nope")).is_err());
}

#[cfg(target_os = "macos")]
mod images {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use wrangle_io::{FsType, PhysicalDevice};

    fn enabled() -> bool {
        std::env::var("WRANGLE_DEVICE_TEST").is_ok_and(|v| v == "1")
    }

    struct Image {
        mount: PathBuf,
        disk: String,
        _dir: tempfile::TempDir,
    }

    impl Drop for Image {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force", &self.disk])
                .status();
        }
    }

    fn make_image(fs: &str) -> Image {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("t.dmg");
        let mount = dir.path().join("mnt");
        std::fs::create_dir(&mount).unwrap();
        let ok = Command::new("hdiutil")
            .args(["create", "-quiet", "-size", "64m", "-fs", fs, "-volname"])
            .arg("WRDEV")
            .arg(&img)
            .status()
            .unwrap()
            .success();
        assert!(ok, "hdiutil create failed");
        let out = Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-noverify", "-mountpoint"])
            .arg(&mount)
            .arg(&img)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "hdiutil attach: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let disk = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .find(|w| w.starts_with("/dev/disk"))
            .expect("device in hdiutil output")
            .to_string();
        Image {
            mount,
            disk,
            _dir: dir,
        }
    }

    #[test]
    fn disk_images_are_distinct_devices() {
        if !enabled() {
            eprintln!("skipped: set WRANGLE_DEVICE_TEST=1");
            return;
        }
        // APFS exercises the container -> physical store walk; FAT a plain
        // partition.
        let a = make_image("APFS");
        let b = make_image("MS-DOS FAT32");
        let da = physical_devices(&a.mount).unwrap();
        let db = physical_devices(&b.mount).unwrap();
        let boot = physical_devices(std::path::Path::new("/")).unwrap();
        eprintln!("image a: {da:?}\nimage b: {db:?}\nboot: {boot:?}");
        for s in [&da, &db, &boot] {
            assert!(!s.has_unknown(), "unknown identity: {s:?}");
        }
        assert!(!same_physical(&da, &db));
        assert!(!same_physical(&da, &boot));
        assert!(!same_physical(&db, &boot));
        // Two folders on one image are one device.
        std::fs::create_dir(a.mount.join("x")).unwrap();
        assert!(same_physical(
            &da,
            &physical_devices(&a.mount.join("x")).unwrap()
        ));
        // Each image resolves to its own whole disk.
        let whole = |s: &wrangle_io::DeviceSet| -> Vec<String> {
            s.iter()
                .filter_map(|d| match d {
                    PhysicalDevice::Disk {
                        bsd_or_kernel_name, ..
                    } => Some(format!("/dev/{bsd_or_kernel_name}")),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(whole(&da), vec![a.disk.clone()]);
        assert_eq!(whole(&db), vec![b.disk.clone()]);
        assert_eq!(filesystem_type(&a.mount).unwrap(), FsType::Apfs);
        assert_eq!(filesystem_type(&b.mount).unwrap(), FsType::Fat);
    }
}
