#![cfg(unix)]
//! Cache-bypass test (plan §8.3).
//!
//! Writes a file onto a small disk image, corrupts the file's bytes *on the
//! raw device* behind the OS page cache, then reads it with
//! `UncachedReader`. The uncached read MUST see the corruption. If it sees
//! the original bytes, verification would be reading RAM and proving nothing.
//!
//! Two variants:
//! - cold: the file was only written (with the cache-avoiding writer).
//! - warm: the file was also read normally first, so its pages are in the page
//!   cache. This catches the macOS `F_NOCACHE` trap (it does not evict).
//!
//! Needs a disk image: on macOS `hdiutil` (no root); on Linux a loop device
//! (root). Opt in with `WRANGLE_CACHE_TEST=1`; CI sets it.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use wrangle_io::{AlignedBuf, DestWriter, UncachedReader};

const SECTOR: usize = 4096;
const FILE_LEN: usize = 1 << 20;

fn enabled() -> bool {
    std::env::var("WRANGLE_CACHE_TEST").is_ok_and(|v| v == "1")
}

/// Deterministic, non-repeating content with a unique 32-byte marker at the start.
fn content(tag: u8) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ tag as u64;
    let mut v = Vec::with_capacity(FILE_LEN);
    v.extend_from_slice(b"WRANGLE-CACHE-BYPASS-MARKER-");
    v.extend_from_slice(&[tag; 4]);
    while v.len() < FILE_LEN {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(FILE_LEN);
    v
}

fn uncached_read_all(p: &Path) -> Vec<u8> {
    let mut r = UncachedReader::open(p).expect("open uncached");
    let mut buf = AlignedBuf::new(256 * 1024);
    let mut out = Vec::new();
    loop {
        let n = r.read_chunk(&mut buf).expect("uncached read");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf);
    }
    out
}

/// Finds the marker on the raw device and flips one byte in the same sector,
/// writing through the raw device (which the filesystem cache doesn't see).
fn corrupt_on_raw_device(raw_dev: &Path, marker: &[u8]) -> u64 {
    let mut dev = OpenOptions::new()
        .read(true)
        .write(true)
        .open(raw_dev)
        .unwrap_or_else(|e| panic!("open raw device {}: {e}", raw_dev.display()));
    let mut chunk = AlignedBuf::new(1 << 20);
    let mut base = 0u64;
    loop {
        let spare = chunk.spare_mut();
        let n = dev.read(spare).expect("raw read");
        assert!(n > 0, "marker not found on raw device");
        if let Some(pos) = spare[..n].windows(marker.len()).position(|w| w == marker) {
            let abs = base + pos as u64;
            let sector_start = abs / SECTOR as u64 * SECTOR as u64;
            let mut sector = AlignedBuf::new(SECTOR);
            sector.set_len(SECTOR);
            dev.seek(SeekFrom::Start(sector_start)).unwrap();
            dev.read_exact(&mut sector).unwrap();
            let flip = (abs - sector_start) as usize + marker.len() + 100;
            sector[flip] ^= 0xFF;
            dev.seek(SeekFrom::Start(sector_start)).unwrap();
            dev.write_all(&sector).unwrap();
            dev.sync_all().ok();
            return abs;
        }
        base += n as u64;
    }
}

struct Image {
    mount: PathBuf,
    raw: PathBuf,
    #[cfg(target_os = "macos")]
    disk: String,
    #[cfg(target_os = "linux")]
    loopdev: String,
    _dir: tempfile::TempDir,
}

#[cfg(target_os = "macos")]
fn make_image() -> Image {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("t.dmg");
    let mount = dir.path().join("mnt");
    std::fs::create_dir(&mount).unwrap();
    let ok = Command::new("hdiutil")
        .args([
            "create",
            "-quiet",
            "-size",
            "64m",
            "-fs",
            // WRANGLE_CACHE_TEST_FS picks another file system (e.g. ExFAT,
            // HFS+); FAT32 by default.
            &std::env::var("WRANGLE_CACHE_TEST_FS").unwrap_or_else(|_| "MS-DOS FAT32".into()),
            "-volname",
            "WRTEST",
        ])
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
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Whole disk (for detach) is the first device; the mounted partition is
    // the device on the line that names the mount point.
    let disk = stdout
        .split_whitespace()
        .find(|w| w.starts_with("/dev/disk"))
        .expect("device in hdiutil output")
        .to_string();
    let part = stdout
        .lines()
        .find(|l| l.contains(mount.to_str().unwrap()) || l.contains("/mnt"))
        .and_then(|l| l.split_whitespace().next())
        .expect("mounted partition in hdiutil output")
        .to_string();
    let raw = PathBuf::from(part.replace("/dev/disk", "/dev/rdisk"));
    Image {
        mount,
        raw,
        disk,
        _dir: dir,
    }
}

#[cfg(target_os = "macos")]
impl Drop for Image {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force", &self.disk])
            .status();
    }
}

#[cfg(target_os = "linux")]
fn make_image() -> Image {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("t.img");
    let mount = dir.path().join("mnt");
    std::fs::create_dir(&mount).unwrap();
    File::create(&img).unwrap().set_len(32 << 20).unwrap();
    assert!(Command::new("mkfs.ext4")
        .args(["-q", "-F"])
        .arg(&img)
        .status()
        .unwrap()
        .success());
    let out = Command::new("losetup")
        .args(["--find", "--show"])
        .arg(&img)
        .output()
        .unwrap();
    assert!(out.status.success(), "losetup (needs root)");
    let loopdev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(Command::new("mount")
        .arg(&loopdev)
        .arg(&mount)
        .status()
        .unwrap()
        .success());
    Image {
        mount,
        raw: PathBuf::from(&loopdev),
        loopdev,
        _dir: dir,
    }
}

#[cfg(target_os = "linux")]
impl Drop for Image {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.mount).status();
        let _ = Command::new("losetup").args(["-d", &self.loopdev]).status();
    }
}

fn run(warm: bool) {
    if !enabled() {
        eprintln!("skipped: set WRANGLE_CACHE_TEST=1 to run");
        return;
    }
    let image = make_image();
    let tag = if warm { 2 } else { 1 };
    let data = content(tag);
    let path = image.mount.join("clip.bin");

    let mut w = DestWriter::create_new(&path).unwrap();
    w.write_all(&data).unwrap();
    w.finish().unwrap();

    if warm {
        // Normal, cached read: puts the file's pages in the page cache.
        let mut s = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut s).unwrap();
        assert_eq!(s, data);
    }

    corrupt_on_raw_device(&image.raw, &data[..32]);

    // Informational: does a normal read still see the old bytes? If yes, the
    // test is genuinely exercising the cache.
    let cached = std::fs::read(&path).unwrap();
    eprintln!(
        "normal read after raw corruption sees: {}",
        if cached == data {
            "ORIGINAL (served from cache)"
        } else {
            "corrupted"
        }
    );

    let got = uncached_read_all(&path);
    assert_eq!(got.len(), data.len());
    assert_ne!(
        got, data,
        "uncached read returned the original bytes after on-media corruption: \
         cache bypass is BROKEN (warm={warm})"
    );
}

#[test]
fn cache_bypass_cold() {
    run(false);
}

#[test]
fn cache_bypass_warm() {
    run(true);
}
