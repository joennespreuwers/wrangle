//! `wrangle verify <folder>`: re-check a drive against its ASC MHL history
//! (and nested histories), reading every file uncached.

use std::io;
use std::path::Path;
use std::str::FromStr;
use wrangle_hash::HashAlgo;
use wrangle_io::{AlignedBuf, UncachedReader};

pub type FolderVerifyReport = wrangle_mhl::VerifyReport;

/// Hashes one file uncached.
pub fn hash_file_uncached(path: &Path, algo: HashAlgo, buf: &mut AlignedBuf) -> io::Result<String> {
    let mut r = UncachedReader::open(path)?;
    let mut h = algo.hasher();
    loop {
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
    mut on_file: impl FnMut(&Path),
) -> Result<FolderVerifyReport, wrangle_mhl::Error> {
    let mut buf = AlignedBuf::new(8 << 20);
    wrangle_mhl::verify(root, &Default::default(), |path, format| {
        let Ok(algo) = HashAlgo::from_str(format) else {
            return Ok(None);
        };
        on_file(path);
        hash_file_uncached(path, algo, &mut buf).map(Some)
    })
}
