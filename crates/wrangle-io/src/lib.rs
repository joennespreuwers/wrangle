//! Platform I/O for Wrangle.
//!
//! Everything here exists to make one promise true: when Wrangle says a file
//! was verified, the bytes were read back from the storage media, not from RAM.
//! See `docs/VERIFICATION.md` for the reasoning behind each call.
//!
//! Supported: macOS, Linux, Windows. All OS-specific code lives in the
//! `platform` modules at the bottom; the public API is identical everywhere.

mod buf;
mod device;

pub use buf::{AlignedBuf, BufPool, PooledBuf, ALIGN};
pub use device::{
    filesystem_type, find_volume, physical_devices, same_physical, same_physical_signed, volumes,
    DeviceSet, FsType, PhysicalDevice, Volume,
};

use serde::Serialize;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

/// How a read avoided the OS page cache. Recorded in reports.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CacheBypass {
    /// macOS `F_NOCACHE`, after evicting already-cached pages with
    /// `msync(MS_INVALIDATE)`.
    NoCache,
    /// Linux `O_DIRECT`.
    DirectIo,
    /// Linux fallback when `O_DIRECT` is refused (tmpfs, some FUSE):
    /// `posix_fadvise(DONTNEED)` before reading. Weaker; always reported.
    FadviseFallback,
    /// Windows `FILE_FLAG_NO_BUFFERING`.
    NoBuffering,
}

/// How a file's data was flushed to stable storage. Recorded in reports.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SyncMethod {
    /// macOS `F_FULLFSYNC`: also flushes the drive's own write cache.
    FullFsync,
    /// `fsync`: a full flush on Linux. On macOS only used when the filesystem
    /// refuses `F_FULLFSYNC` (some network/FUSE filesystems).
    Fsync,
    /// Windows `FlushFileBuffers`.
    FlushFileBuffers,
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// A file opened for reading that bypasses the OS page cache.
pub struct UncachedReader {
    file: File,
    size: u64,
    offset: u64,
    bypass: CacheBypass,
}

impl UncachedReader {
    /// Opens `path` for an uncached, read-only, sequential read.
    ///
    /// Wrangle never opens a source for writing; this is the only way it opens
    /// files on a camera card.
    pub fn open(path: &Path) -> io::Result<Self> {
        let (file, bypass) = platform::open_uncached(path)?;
        let size = file.metadata()?.len();
        Ok(UncachedReader {
            file,
            size,
            offset: 0,
            bypass,
        })
    }

    pub fn bypass(&self) -> CacheBypass {
        self.bypass
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Fills `buf` (from its start) up to its capacity or to the end of the
    /// file. Returns the number of bytes read; 0 means end of file.
    ///
    /// Reads always start at aligned offsets and ask for aligned lengths,
    /// which `O_DIRECT` and `FILE_FLAG_NO_BUFFERING` require. The size taken
    /// at open decides where the file ends, so a short read at the tail never
    /// leaves us at an unaligned offset. A file that grows while being read is
    /// caught by the caller's re-stat.
    pub fn read_chunk(&mut self, buf: &mut AlignedBuf) -> io::Result<usize> {
        let cap = buf.capacity();
        let mut filled = 0usize;
        let dst = buf.spare_mut();
        while filled < cap && self.offset < self.size {
            let remaining = self.size - self.offset;
            // Aligned request length; may extend past EOF, which is fine.
            let want = ((cap - filled) as u64).min(remaining.div_ceil(ALIGN as u64) * ALIGN as u64)
                as usize;
            match self.file.read(&mut dst[filled..filled + want]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "file shorter than expected: got {} of {} bytes",
                            self.offset, self.size
                        ),
                    ))
                }
                Ok(n) => {
                    // If the file grew since open, ignore bytes past `size`.
                    let n = (n as u64).min(remaining) as usize;
                    filled += n;
                    self.offset += n as u64;
                    if n % ALIGN != 0 && self.offset < self.size {
                        // A short, unaligned read before EOF: uncached I/O
                        // can't continue from an unaligned offset. Fail loudly
                        // instead of guessing.
                        return Err(io::Error::other(format!(
                            "unaligned short read ({n} bytes) at offset {} of {}",
                            self.offset, self.size
                        )));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        buf.set_len(filled);
        Ok(filled)
    }
}

/// Tries to drop any pages of `path` that are already in the OS page cache.
///
/// On macOS `F_NOCACHE` does not evict pages that are already cached, so an
/// "uncached" read of a file that Spotlight (or anything else) read earlier can
/// still come from RAM. [`UncachedReader::open`] calls this itself.
pub fn evict_cached_pages(path: &Path) -> io::Result<()> {
    platform::evict(path)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// A destination file being written. Created exclusively (never overwrites).
pub struct DestWriter {
    file: File,
    written: u64,
}

impl DestWriter {
    /// Creates `path`, failing if anything already exists there.
    pub fn create_new(path: &Path) -> io::Result<Self> {
        let file = platform::create_new(path)?;
        Ok(DestWriter { file, written: 0 })
    }

    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        self.written += data.len() as u64;
        Ok(())
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Flushes data and metadata to stable storage, then drops the file's
    /// cached pages where the platform allows it. Consumes the writer.
    pub fn finish(self) -> io::Result<SyncMethod> {
        let method = full_sync(&self.file)?;
        platform::after_sync_drop_cache(&self.file);
        Ok(method)
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

/// The strongest flush the platform offers for `file`.
pub fn full_sync(file: &File) -> io::Result<SyncMethod> {
    platform::full_sync(file)
}

/// Flushes a directory, so a rename inside it is durable. On Windows this is
/// a no-op: NTFS journals metadata and directories can't be flushed by
/// handle without write access.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    platform::sync_dir(dir)
}

/// Renames `from` to `to`, failing with `AlreadyExists` if `to` exists.
/// Plain `std::fs::rename` silently replaces the target; Wrangle never
/// overwrites.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    platform::rename_noreplace(from, to)
}

/// Free bytes available to this user on the volume holding `path`.
pub fn free_space(path: &Path) -> io::Result<u64> {
    platform::free_space(path)
}

/// An identifier of the volume holding `path` (`st_dev` on Unix, the volume
/// serial number on Windows). Two paths with the same id are on the same
/// volume. Note: different ids do NOT prove different physical disks
/// (plan §3.7); that check comes later.
pub fn volume_id(path: &Path) -> io::Result<u64> {
    platform::volume_id(path)
}

// ---------------------------------------------------------------------------
// Unix (shared by macOS and Linux)
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod unix {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    pub fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    }

    pub fn cstr(p: &Path) -> io::Result<CString> {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
    }

    pub fn create_new(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(path)
    }

    pub fn sync_dir(dir: &Path) -> io::Result<()> {
        let f = File::open(dir)?;
        super::platform::full_sync(&f).map(|_| ())
    }

    pub fn free_space(path: &Path) -> io::Result<u64> {
        let c = cstr(path)?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: c is a valid C string, st is a valid out pointer.
        cvt(unsafe { libc::statvfs(c.as_ptr(), &mut st) })?;
        #[allow(clippy::unnecessary_cast)]
        Ok(st.f_bavail as u64 * st.f_frsize as u64)
    }

    pub fn volume_id(path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.dev())
    }

    /// Fallback for filesystems without an atomic no-replace rename.
    /// Check-then-rename: the race only matters if something else writes into
    /// a folder Wrangle created for this job.
    pub fn rename_checked(from: &Path, to: &Path) -> io::Result<()> {
        if to.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "target exists",
            ));
        }
        std::fs::rename(from, to)
    }
}

// ---------------------------------------------------------------------------
// macOS
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod platform {
    pub use super::unix::{create_new as create_new_plain, free_space, sync_dir, volume_id};
    use super::unix::{cstr, cvt};
    use super::*;
    use std::os::unix::io::AsRawFd;

    pub fn open_uncached(path: &Path) -> io::Result<(File, CacheBypass)> {
        evict(path)?;
        let file = File::open(path)?;
        let fd = file.as_raw_fd();
        // SAFETY: valid fd, documented fcntl commands.
        cvt(unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) })?;
        // Read-ahead would pull pages into the cache we're avoiding.
        cvt(unsafe { libc::fcntl(fd, libc::F_RDAHEAD, 0) })?;
        Ok((file, CacheBypass::NoCache))
    }

    pub fn create_new(path: &Path) -> io::Result<File> {
        let file = create_new_plain(path)?;
        // Without this, written pages stay in the unified buffer cache and a
        // later F_NOCACHE read would be served from them.
        // SAFETY: valid fd.
        cvt(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) })?;
        Ok(file)
    }

    pub fn full_sync(file: &File) -> io::Result<SyncMethod> {
        // SAFETY: valid fd.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
            return Ok(SyncMethod::FullFsync);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            // Filesystems without F_FULLFSYNC support (SMB, some FUSE).
            Some(libc::ENOTSUP) | Some(libc::EINVAL) | Some(libc::ENOTTY) => {
                file.sync_all()?;
                Ok(SyncMethod::Fsync)
            }
            _ => Err(err),
        }
    }

    pub fn after_sync_drop_cache(_file: &File) {
        // The writer used F_NOCACHE; nothing to drop.
    }

    /// Map the file and invalidate the mapping's pages. On XNU,
    /// `msync(MS_INVALIDATE)` on a shared file mapping discards the file's
    /// clean pages from the unified buffer cache. Proven necessary by the
    /// `cache_bypass_warm` test: without it, F_NOCACHE reads return stale
    /// cached data.
    pub fn evict(path: &Path) -> io::Result<()> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        // Map in windows so huge files don't need a huge address range.
        const WINDOW: u64 = 1 << 30;
        let mut off = 0u64;
        while off < len {
            let n = (len - off).min(WINDOW) as usize;
            // SAFETY: mapping a file we hold open, read-only.
            let addr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    n,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    off as libc::off_t,
                )
            };
            if addr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: addr/n come from the successful mmap above.
            let rc = unsafe { libc::msync(addr, n, libc::MS_INVALIDATE) };
            let err = io::Error::last_os_error();
            unsafe { libc::munmap(addr, n) };
            if rc != 0 {
                return Err(err);
            }
            off += n as u64;
        }
        Ok(())
    }

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let (a, b) = (cstr(from)?, cstr(to)?);
        // SAFETY: valid C strings.
        match cvt(unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) }) {
            Ok(_) => Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL)) => {
                super::unix::rename_checked(from, to)
            }
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod platform {
    use super::unix::cstr;
    pub use super::unix::{create_new, free_space, sync_dir, volume_id};
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    pub fn open_uncached(path: &Path) -> io::Result<(File, CacheBypass)> {
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(path)
        {
            Ok(f) => Ok((f, CacheBypass::DirectIo)),
            // tmpfs and some FUSE filesystems refuse O_DIRECT.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                evict(path)?;
                let f = File::open(path)?;
                Ok((f, CacheBypass::FadviseFallback))
            }
            Err(e) => Err(e),
        }
    }

    pub fn full_sync(file: &File) -> io::Result<SyncMethod> {
        file.sync_all()?;
        Ok(SyncMethod::Fsync)
    }

    pub fn after_sync_drop_cache(file: &File) {
        // Pages are clean after fsync, so DONTNEED can drop them.
        // SAFETY: valid fd.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }

    pub fn evict(path: &Path) -> io::Result<()> {
        let f = File::open(path)?;
        // SAFETY: valid fd.
        let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let (a, b) = (cstr(from)?, cstr(to)?);
        // SAFETY: valid C strings; raw syscall so older glibc works too.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            // Filesystems (or kernels) without RENAME_NOREPLACE support.
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
                super::unix::rename_checked(from, to)
            }
            _ => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetFileInformationByHandle, MoveFileExW, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, FILE_FLAG_SEQUENTIAL_SCAN,
        MOVEFILE_WRITE_THROUGH,
    };

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn open_uncached(path: &Path) -> io::Result<(File, CacheBypass)> {
        // Reads must be sector-aligned in offset, length and buffer address;
        // AlignedBuf and read_chunk guarantee 4 KiB alignment.
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)?;
        Ok((f, CacheBypass::NoBuffering))
    }

    pub fn create_new(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }

    pub fn full_sync(file: &File) -> io::Result<SyncMethod> {
        // std's sync_all is FlushFileBuffers on Windows.
        file.sync_all()?;
        Ok(SyncMethod::FlushFileBuffers)
    }

    pub fn after_sync_drop_cache(_file: &File) {
        // Non-buffered reads go to the device regardless of cached pages.
    }

    pub fn evict(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn sync_dir(_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let (a, b) = (wide(from), wide(to));
        // No MOVEFILE_REPLACE_EXISTING: fails if `to` exists.
        // SAFETY: valid NUL-terminated wide strings.
        let ok = unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn free_space(path: &Path) -> io::Result<u64> {
        let p = wide(path);
        let mut avail: u64 = 0;
        // SAFETY: valid wide string and out pointer; other outs may be null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                p.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(avail)
        }
    }

    pub fn volume_id(path: &Path) -> io::Result<u64> {
        // BACKUP_SEMANTICS lets us open directories.
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: valid handle and out pointer.
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.dwVolumeSerialNumber as u64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_uncached_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        let data: Vec<u8> = (0..(3 * ALIGN + 123)).map(|i| (i % 253) as u8).collect();
        let mut w = DestWriter::create_new(&p).unwrap();
        w.write_all(&data).unwrap();
        w.finish().unwrap();

        let mut r = UncachedReader::open(&p).unwrap();
        let mut buf = AlignedBuf::new(2 * ALIGN);
        let mut out = Vec::new();
        loop {
            let n = r.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf);
        }
        assert_eq!(out, data);
    }

    #[test]
    fn create_new_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        std::fs::write(&p, b"existing").unwrap();
        assert!(DestWriter::create_new(&p).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"existing");
    }

    #[test]
    fn rename_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"new").unwrap();
        std::fs::write(&b, b"old").unwrap();
        assert!(rename_noreplace(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"old");
        std::fs::remove_file(&b).unwrap();
        rename_noreplace(&a, &b).unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"new");
    }

    #[test]
    fn empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("empty");
        DestWriter::create_new(&p).unwrap().finish().unwrap();
        let mut r = UncachedReader::open(&p).unwrap();
        let mut buf = AlignedBuf::new(ALIGN);
        assert_eq!(r.read_chunk(&mut buf).unwrap(), 0);
    }

    #[test]
    fn volume_and_space() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(volume_id(dir.path()).unwrap(), volume_id(&sub).unwrap());
        assert!(free_space(dir.path()).unwrap() > 0);
    }
}
