//! The I/O boundary of the engine.
//!
//! Every file operation the engine performs on a source or destination goes
//! through [`Io`]. Production uses [`RealIo`] (backed by `wrangle-io`); tests
//! wrap it to inject faults (bit flips, EIO, ENOSPC, vanished devices) and
//! prove that no fault ever produces a false "verified" (plan §8.1).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
use wrangle_io::{AlignedBuf, CacheBypass, DeviceSet, FsType, SyncMethod};

/// An open source or destination file being read uncached.
pub trait ReadFile: Send {
    /// Size at open.
    fn size(&self) -> u64;
    fn bypass(&self) -> CacheBypass;
    /// Fill `buf` from its start; returns bytes read, 0 at end of file.
    fn read_chunk(&mut self, buf: &mut AlignedBuf) -> io::Result<usize>;
}

/// A destination file being written (created exclusively).
pub trait WriteFile: Send {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
    fn set_modified(&mut self, t: SystemTime) -> io::Result<()>;
    /// Full flush to stable storage.
    fn finish(self: Box<Self>) -> io::Result<SyncMethod>;
}

pub trait Io: Send + Sync {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>>;
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>>;
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    /// The physical devices behind `path` (plan §3.7). Tests override this
    /// to simulate separate drives.
    fn devices(&self, path: &Path) -> io::Result<DeviceSet> {
        wrangle_io::physical_devices(path)
    }
    /// The filesystem holding `path` (name rules, FAT32 size limit).
    fn filesystem(&self, path: &Path) -> io::Result<FsType> {
        wrangle_io::filesystem_type(path)
    }
    /// Is the volume holding `dir` still connected? Asked after an I/O error
    /// to tell "this file failed" from "the drive is gone".
    fn is_present(&self, dir: &Path) -> bool {
        dir.is_dir()
    }
}

pub type SharedIo = Arc<dyn Io>;

/// Production I/O.
pub struct RealIo;

struct RealRead(wrangle_io::UncachedReader);

impl ReadFile for RealRead {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn bypass(&self) -> CacheBypass {
        self.0.bypass()
    }
    fn read_chunk(&mut self, buf: &mut AlignedBuf) -> io::Result<usize> {
        self.0.read_chunk(buf)
    }
}

struct RealWrite(wrangle_io::DestWriter);

impl WriteFile for RealWrite {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.0.write_all(data)
    }
    fn set_modified(&mut self, t: SystemTime) -> io::Result<()> {
        self.0.file().set_modified(t)
    }
    fn finish(self: Box<Self>) -> io::Result<SyncMethod> {
        self.0.finish()
    }
}

impl Io for RealIo {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadFile>> {
        Ok(Box::new(RealRead(wrangle_io::UncachedReader::open(path)?)))
    }
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn WriteFile>> {
        Ok(Box::new(RealWrite(wrangle_io::DestWriter::create_new(
            path,
        )?)))
    }
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        wrangle_io::rename_noreplace(from, to)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        wrangle_io::sync_dir(dir)
    }
}
