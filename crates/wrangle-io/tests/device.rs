//! Physical device identity (plan §3.7).
//!
//! The always-on test checks that a folder and its subfolder are the same
//! device. The disk image tests (macOS without root, Linux with root for loop
//! devices) check that an image counts as the drive that holds its file; opt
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn enabled() -> bool {
    let on = std::env::var("WRANGLE_DEVICE_TEST").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set WRANGLE_DEVICE_TEST=1");
    }
    on
}

#[cfg(target_os = "macos")]
mod images {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use wrangle_io::FsType;

    struct Image {
        mount: PathBuf,
        disk: String,
        file: PathBuf,
    }

    impl Drop for Image {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force", &self.disk])
                .status();
        }
    }

    fn sh(cmd: &str, args: &[&str]) -> String {
        let out = Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{cmd} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Creates an image in `dir` and mounts it in `mounts`. The name has characters that a
    /// file URL escapes.
    fn make_image(
        mounts: &Path,
        dir: &Path,
        name: &str,
        size: &str,
        fs: &str,
        kind: &[&str],
    ) -> Image {
        let file = dir.join(name);
        let mount = mounts.join(format!("mnt {name}"));
        std::fs::create_dir(&mount).unwrap();
        let f = file.to_str().unwrap();
        let mut args = vec!["create", "-quiet", "-size", size, "-fs", fs];
        args.extend(["-volname", "WRDEV"]);
        args.extend(kind);
        args.push(f);
        sh("hdiutil", &args);
        let m = mount.to_str().unwrap();
        let out = sh(
            "hdiutil",
            &["attach", "-nobrowse", "-noverify", "-mountpoint", m, f],
        );
        let disk = out
            .split_whitespace()
            .find(|w| w.starts_with("/dev/disk"))
            .expect("device in hdiutil output")
            .to_string();
        Image { mount, disk, file }
    }

    #[test]
    fn disk_images_are_the_drive_that_holds_them() {
        if !enabled() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = physical_devices(dir.path()).unwrap();
        assert!(!host.has_unknown(), "{host:?}");
        // APFS exercises the container -> physical store walk, FAT a plain
        // partition, the bundle an image that is a folder.
        let a = make_image(dir.path(), dir.path(), "é a%.dmg", "200m", "APFS", &[]);
        let b = make_image(dir.path(), dir.path(), "b.dmg", "64m", "MS-DOS FAT32", &[]);
        let bundle = ["-type", "SPARSEBUNDLE"];
        let c = make_image(
            dir.path(),
            dir.path(),
            "c.sparsebundle",
            "64m",
            "ExFAT",
            &bundle,
        );
        // An image on an image.
        let n = make_image(dir.path(), &a.mount, "n.dmg", "20m", "ExFAT", &[]);
        for i in [&a, &b, &c, &n] {
            let d = physical_devices(&i.mount).unwrap();
            eprintln!("{}: {d:?}", i.file.display());
            assert_eq!(d, host);
        }
        assert_eq!(filesystem_type(&a.mount).unwrap(), FsType::Apfs);
        assert_eq!(filesystem_type(&b.mount).unwrap(), FsType::Fat);

        // The image file can't be found any more: not a drive of its own.
        std::fs::rename(&b.file, dir.path().join("moved.dmg")).unwrap();
        let d = physical_devices(&b.mount).unwrap();
        eprintln!("moved: {d:?}");
        assert!(d == host || d.has_unknown());
        assert!(same_physical(&d, &host));
    }

    /// The newer disk image driver (`diskutil image`, macOS 26).
    #[test]
    fn asif_images_are_the_drive_that_holds_them() {
        if !enabled() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("é x%.asif");
        let f = file.to_str().unwrap();
        let made = Command::new("diskutil")
            .args(["image", "create", "blank", "--format", "ASIF"])
            .args(["--size", "100m", "--volumeName", "WRASIF", f])
            .output()
            .unwrap();
        if !made.status.success() || !file.exists() {
            eprintln!("skipped: this macOS can't create ASIF images");
            return;
        }
        let out = sh("diskutil", &["image", "attach", f]);
        let disk = out.split_whitespace().next().unwrap().to_string();
        let mount = out
            .lines()
            .filter_map(|l| l.find("/Volumes/").map(|i| PathBuf::from(l[i..].trim())))
            .next()
            .expect("a mounted volume");
        let i = Image { mount, disk, file };
        let d = physical_devices(&i.mount).unwrap();
        eprintln!("{d:?}");
        assert_eq!(d, physical_devices(dir.path()).unwrap());
    }

    #[test]
    fn a_ram_disk_is_not_a_drive() {
        if !enabled() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let disk = sh("hdiutil", &["attach", "-nomount", "ram://65536"]);
        let i = Image {
            mount: dir.path().join("mnt"),
            disk: disk.trim().to_string(),
            file: PathBuf::new(),
        };
        std::fs::create_dir(&i.mount).unwrap();
        sh("newfs_msdos", &["-v", "WRRAM", &i.disk]);
        let m = i.mount.to_str().unwrap();
        sh("mount", &["-t", "msdos", &i.disk, m]);
        let d = physical_devices(&i.mount).unwrap();
        eprintln!("{d:?}");
        assert!(same_physical(&d, &physical_devices(dir.path()).unwrap()));
    }
}

/// Needs root (loop devices).
#[cfg(target_os = "linux")]
#[test]
fn loop_devices_are_the_drive_that_holds_them() {
    use std::process::Command;
    if !enabled() {
        return;
    }
    let sh = |cmd: &str, args: &[&str]| {
        let out = Command::new(cmd).args(args).output().unwrap();
        assert!(out.status.success(), "{cmd} {args:?}: {out:?}");
    };
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a b.img");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    std::fs::File::create(&img)
        .unwrap()
        .set_len(32 << 20)
        .unwrap();
    let (i, m) = (img.to_str().unwrap(), mnt.to_str().unwrap());
    sh("mkfs.ext4", &["-q", "-F", i]);
    sh("mount", &["-o", "loop", i, m]);
    let host = physical_devices(dir.path()).unwrap();
    let on_image = physical_devices(&mnt).unwrap();
    // Deleted while mounted: it can't be found any more.
    std::fs::remove_file(&img).unwrap();
    let deleted = physical_devices(&mnt).unwrap();
    sh("umount", &[m]);
    eprintln!("host {host:?}\nimage {on_image:?}\ndeleted {deleted:?}");
    assert!(!host.has_unknown());
    assert_eq!(on_image, host);
    assert!(deleted.has_unknown() && same_physical(&deleted, &host));
}
