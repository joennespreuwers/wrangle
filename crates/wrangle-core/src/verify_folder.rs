//! `wrangle verify <folder>`: re-check a drive against its ASC MHL history
//! (and nested histories), reading every file uncached.

use std::io;
use std::path::Path;
use std::str::FromStr;
use wrangle_hash::HashAlgo;
use wrangle_io::{AlignedBuf, UncachedReader};

pub type FolderVerifyReport = wrangle_mhl::VerifyReport;

/// Hashes one file uncached in several formats, in one read. Fails with
/// `Interrupted` as soon as `stop` says so, at most one buffer later.
fn hash_file_uncached(
    path: &Path,
    algos: &[HashAlgo],
    buf: &mut AlignedBuf,
    stop: &dyn Fn() -> bool,
) -> io::Result<Vec<String>> {
    let mut r = UncachedReader::open(path)?;
    let mut hs: Vec<_> = algos.iter().map(|a| a.hasher()).collect();
    loop {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = r.read_chunk(buf)?;
        if n == 0 {
            break;
        }
        for h in &mut hs {
            h.update(buf);
        }
    }
    Ok(hs.into_iter().map(|h| h.finish().to_mhl_string()).collect())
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
    let res = wrangle_mhl::verify_multi(root, &Default::default(), |path, formats| {
        let wanted: Vec<Option<HashAlgo>> =
            formats.iter().map(|f| HashAlgo::from_str(f).ok()).collect();
        let mut algos: Vec<HashAlgo> = Vec::new();
        for a in wanted.iter().flatten() {
            if !algos.contains(a) {
                algos.push(*a);
            }
        }
        if algos.is_empty() {
            return Ok(vec![None; formats.len()]);
        }
        on_file(path);
        let r = hash_file_uncached(path, &algos, &mut buf, stop);
        stopped = stop() && matches!(&r, Err(e) if e.kind() == io::ErrorKind::Interrupted);
        let digests = r?;
        Ok(wanted
            .iter()
            .map(|w| {
                let i = algos.iter().position(|a| Some(*a) == *w)?;
                Some(digests[i].clone())
            })
            .collect())
    });
    if stopped {
        return Ok(None);
    }
    res.map(Some)
}
