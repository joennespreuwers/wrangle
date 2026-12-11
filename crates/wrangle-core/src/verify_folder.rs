//! `wrangle verify <folder>`: re-check a drive against its ASC MHL history
//! (and nested histories), reading every file uncached.

use std::io;
use std::path::Path;
use std::str::FromStr;
use wrangle_hash::HashAlgo;
use wrangle_io::{AlignedBuf, UncachedReader};

pub type FolderVerifyReport = wrangle_mhl::VerifyReport;

/// Hashes one file uncached. Fails with `Interrupted` as soon as `stop` says
/// so, at most one buffer later.
fn hash_file_uncached(
    path: &Path,
    algo: HashAlgo,
    buf: &mut AlignedBuf,
    stop: &dyn Fn() -> bool,
) -> io::Result<String> {
    let mut r = UncachedReader::open(path)?;
    let mut h = algo.hasher();
    loop {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = r.read_chunk(buf)?;
        if n == 0 {
            break;
        }
        h.update(buf);
    }
    Ok(h.finish().to_mhl_string())
}

/// Verifies `root` against its MHL history. `on_file` is called before
/// each file is hashed (progress).
pub fn verify_folder(
    root: &Path,
    on_file: impl FnMut(&Path),
) -> Result<FolderVerifyReport, wrangle_mhl::Error> {
    verify_folder_until(root, on_file, &|| false)
        .map(|r| r.expect("a verification nobody stops runs to its end"))
}

/// Like [`verify_folder`], but gives up when `stop` returns true. It is asked
/// before every buffer (8 MiB), so a large file on a slow drive doesn't hold
/// it up. `Ok(None)`: stopped, so there is no verdict.
pub fn verify_folder_until(
    root: &Path,
    mut on_file: impl FnMut(&Path),
    stop: &dyn Fn() -> bool,
) -> Result<Option<FolderVerifyReport>, wrangle_mhl::Error> {
    let mut buf = AlignedBuf::new(8 << 20);
    let mut stopped = false;
    let res = wrangle_mhl::verify(root, &Default::default(), |path, format| {
        let Ok(algo) = HashAlgo::from_str(format) else {
            return Ok(None);
        };
        on_file(path);
        let r = hash_file_uncached(path, algo, &mut buf, stop);
        stopped = stop() && matches!(&r, Err(e) if e.kind() == io::ErrorKind::Interrupted);
        r.map(Some)
    });
    if stopped {
        return Ok(None);
    }
    res.map(Some)
}
