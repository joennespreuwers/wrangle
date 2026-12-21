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
    /// Only a selection of the source was scanned.
    pub partial: bool,
    /// Folders above the selected files that hold an `ascmhl` history. The
    /// history itself is not copied, but the files are checked against it.
    pub histories_above: Vec<PathBuf>,
}

impl Scan {
    /// The fingerprint of what was scanned. One of a selection never equals
    /// that of a whole card, even if everything on it was selected: the two
    /// jobs have different verdicts.
    pub fn fingerprint(&self) -> String {
        let f = fingerprint(&self.files);
        if self.partial {
            format!("{f}-selection")
        } else {
            f
        }
    }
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
            format!(
                "source is not a folder: {} (to copy single files, give the folder as the \
                 source and the files as the selection)",
                root.display()
            ),
        ));
    }
    let mut out = Scan::default();
    walk(root, Path::new(""), ignore, &mut out)?;
    out.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// Scans only `selection` (files and folders relative to `root`); an empty
/// selection is the whole source. Nothing else in the source is walked: one
/// clip can be picked out of a large folder.
pub fn scan_selection(root: &Path, ignore: &[String], selection: &[PathBuf]) -> io::Result<Scan> {
    if selection.is_empty() {
        return scan(root, ignore);
    }
    let bad = |p: &Path, why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("selected {}: {why}", p.display()),
        )
    };
    // Real paths, so a name typed in another case on a case-insensitive
    // drive is copied under the name it has on the card.
    let real_root = std::fs::canonicalize(root)?;
    let mut rels: Vec<PathBuf> = Vec::new();
    for p in selection {
        if p.as_os_str().is_empty()
            || p.components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(bad(p, "it must be a plain path inside the source"));
        }
        let at = real_root.join(p);
        let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", at.display()));
        if at.symlink_metadata().map_err(named)?.is_symlink() {
            return Err(bad(p, "it is a symlink, which Wrangle does not follow"));
        }
        let real = std::fs::canonicalize(&at).map_err(named)?;
        let rel = real
            .strip_prefix(&real_root)
            .map_err(|_| bad(p, "a symlink takes it outside the source"))?;
        if rel.iter().any(|n| is_ignored(n, ignore)) {
            return Err(bad(p, "it is a system file, which Wrangle never copies"));
        }
        rels.push(rel.to_path_buf());
    }
    // Shorter paths first: what is inside a selected folder is dropped.
    rels.sort_by_key(|r| r.components().count());
    let mut picked: Vec<PathBuf> = Vec::new();
    for r in rels {
        if !picked.iter().any(|p| r.starts_with(p)) {
            picked.push(r);
        }
    }
    picked.sort();

    let mut out = Scan {
        partial: true,
        ..Scan::default()
    };
    let mut above: Vec<PathBuf> = Vec::new();
    for rel in &picked {
        let mut parents: Vec<&Path> = rel.ancestors().skip(1).collect();
        parents.reverse();
        for a in parents {
            if above.iter().any(|x| x == a) {
                continue;
            }
            above.push(a.to_path_buf());
            if !a.as_os_str().is_empty() {
                out.dirs.push(a.to_path_buf());
            }
            let history = a.join(wrangle_mhl::ASCMHL_FOLDER);
            if real_root.join(&history).is_dir() && !crate::mhl::in_ascmhl(a) {
                out.histories_above.push(a.to_path_buf());
            }
        }
        let m = real_root.join(rel).symlink_metadata()?;
        if m.is_dir() {
            out.dirs.push(rel.clone());
            walk(root, rel, ignore, &mut out)?;
        } else if m.is_file() {
            out.files.push(ScanEntry {
                rel: rel.clone(),
                size: m.len(),
                mtime: m.modified()?,
            });
        } else {
            return Err(bad(rel, "it is not a file or a folder"));
        }
    }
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
