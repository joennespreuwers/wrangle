//! Walk the source and build the file list.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// OS junk skipped by default (plan §5.2). Camera sidecars and other hidden
/// files are copied; only these are not.
pub const DEFAULT_IGNORE: &[&str] = &[
    ".DS_Store",
    "._*",
    ".Spotlight-V100",
    ".fseventsd",
    ".Trashes",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
    "System Volume Information",
    "$RECYCLE.BIN",
    "Thumbs.db",
    "desktop.ini",
];

#[derive(Debug, Clone)]
pub struct ScanEntry {
    /// Relative to the source root.
    pub rel: PathBuf,
    pub size: u64,
    pub mtime: SystemTime,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<ScanEntry>,
    /// Every directory (relative), parents before children, including empty ones.
    pub dirs: Vec<PathBuf>,
    pub ignored: Vec<PathBuf>,
    pub symlinks: Vec<PathBuf>,
    /// Sockets, FIFOs and devices: not files, never copied.
    pub special: Vec<PathBuf>,
}

/// The card fingerprint (plan §3.1): a hash of the sorted
/// `(relative path bytes, size, mtime)` list. Two scans with the same
/// fingerprint describe the same card contents. A reused card label with
/// different content gets a different fingerprint (plan §5.5).
pub fn fingerprint(files: &[ScanEntry]) -> String {
    let mut h = wrangle_hash::HashAlgo::Xxh64.hasher();
    for f in files {
        let p = crate::journal::path_to_bytes(&f.rel);
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(&p);
        h.update(&f.size.to_le_bytes());
        let (s, n) = match f.mtime.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => (
                -(e.duration().as_secs() as i64),
                e.duration().subsec_nanos(),
            ),
        };
        h.update(&s.to_le_bytes());
        h.update(&n.to_le_bytes());
    }
    h.update(&(files.len() as u64).to_le_bytes());
    h.finish().hex()
}

pub(crate) fn is_ignored(name: &std::ffi::OsStr, patterns: &[String]) -> bool {
    let name = name.to_string_lossy();
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => *name == **p,
    })
}

pub fn scan(root: &Path, ignore: &[String]) -> io::Result<Scan> {
    let meta = std::fs::metadata(root)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("source is not a folder: {}", root.display()),
        ));
    }
    let mut out = Scan::default();
    walk(root, Path::new(""), ignore, &mut out)?;
    out.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

fn walk(root: &Path, rel: &Path, ignore: &[String], out: &mut Scan) -> io::Result<()> {
    let dir = root.join(rel);
    let named =
        |e: io::Error| io::Error::new(e.kind(), format!("cannot read {}: {e}", dir.display()));
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .map_err(named)?
        .collect::<Result<_, _>>()
        .map_err(named)?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let rel_child = rel.join(&name);
        if is_ignored(&name, ignore) {
            out.ignored.push(rel_child);
            continue;
        }
        let ft = e.file_type()?;
        if ft.is_symlink() {
            out.symlinks.push(rel_child);
        } else if ft.is_dir() {
            out.dirs.push(rel_child.clone());
            walk(root, &rel_child, ignore, out)?;
        } else if ft.is_file() {
            let m = e.metadata()?;
            out.files.push(ScanEntry {
                rel: rel_child,
                size: m.len(),
                mtime: m.modified()?,
            });
        } else {
            // Sockets, fifos, devices: never on a camera card, never copied.
            out.special.push(rel_child);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_junk_keeps_hidden_sidecars() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("CLIPS/A001.RDM")).unwrap();
        std::fs::write(r.join("CLIPS/A001.RDM/A001_001.R3D"), b"x").unwrap();
        std::fs::write(r.join("CLIPS/.sidecar.xml"), b"x").unwrap();
        std::fs::write(r.join(".DS_Store"), b"x").unwrap();
        std::fs::write(r.join("CLIPS/._A001"), b"x").unwrap();
        std::fs::create_dir(r.join(".Spotlight-V100")).unwrap();
        std::fs::create_dir(r.join("EMPTY")).unwrap();

        let ig: Vec<String> = DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect();
        let s = scan(r, &ig).unwrap();
        let files: Vec<_> = s.files.iter().map(|f| f.rel.clone()).collect();
        let expected: Vec<PathBuf> = vec![
            ["CLIPS", ".sidecar.xml"].iter().collect(),
            ["CLIPS", "A001.RDM", "A001_001.R3D"].iter().collect(),
        ];
        assert_eq!(files, expected);
        assert_eq!(s.ignored.len(), 3);
        assert!(s.dirs.contains(&PathBuf::from("EMPTY")));
    }
}
