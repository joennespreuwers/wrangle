//! Checks that run before a single byte is written (plan §5.1).

use crate::scan::Scan;
use crate::JobSpec;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum PreflightError {
    #[error("cannot scan source: {0}")]
    Scan(std::io::Error),
    #[error("no destinations given")]
    NoDestinations,
    #[error("source has no folder name to copy into the destination: {0}")]
    SourceHasNoName(PathBuf),
    #[error("destination is not an existing folder: {0}")]
    DestinationMissing(PathBuf),
    #[error("destination given twice: {0}")]
    DuplicateDestination(PathBuf),
    #[error("destination {dest} is inside the source {src}, or the other way round")]
    Nested { src: PathBuf, dest: PathBuf },
    #[error("destination folder already exists, refusing to merge or overwrite: {0}")]
    TargetExists(PathBuf),
    #[error("destination is not writable: {path}: {error}")]
    NotWritable {
        path: PathBuf,
        error: std::io::Error,
    },
    #[error("not enough free space on the volume holding {path}: need {need} bytes, have {have}")]
    NoSpace { path: PathBuf, need: u64, have: u64 },
    #[error("cannot read destination {path}: {error}")]
    Io {
        path: PathBuf,
        error: std::io::Error,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Warning {
    /// Two destinations share a volume: they count as ONE copy.
    SameVolume { destinations: Vec<PathBuf> },
    /// Symlinks on the source are not followed or copied.
    SymlinksSkipped { count: usize },
    /// Zero-byte files are often a camera fault (plan §5.2).
    ZeroByteFiles { count: usize },
}

pub(crate) struct Plan {
    /// `<dest>/<source name>` per destination, in input order.
    pub roots: Vec<PathBuf>,
    pub warnings: Vec<Warning>,
}

fn canon(p: &Path) -> Result<PathBuf, PreflightError> {
    std::fs::canonicalize(p).map_err(|error| PreflightError::Io {
        path: p.to_path_buf(),
        error,
    })
}

pub(crate) fn preflight(spec: &JobSpec, scan: &Scan, total: u64) -> Result<Plan, PreflightError> {
    if spec.destinations.is_empty() {
        return Err(PreflightError::NoDestinations);
    }
    let source = canon(&spec.source)?;
    let name = source
        .file_name()
        .ok_or_else(|| PreflightError::SourceHasNoName(source.clone()))?
        .to_owned();

    let mut seen: Vec<PathBuf> = Vec::new();
    let mut roots = Vec::new();
    let mut by_volume: HashMap<u64, Vec<PathBuf>> = HashMap::new();

    for d in &spec.destinations {
        if !d.is_dir() {
            return Err(PreflightError::DestinationMissing(d.clone()));
        }
        let dc = canon(d)?;
        if seen.contains(&dc) {
            return Err(PreflightError::DuplicateDestination(d.clone()));
        }
        seen.push(dc.clone());
        let root = dc.join(&name);
        if root.starts_with(&source) || source.starts_with(&dc) {
            return Err(PreflightError::Nested {
                src: source.clone(),
                dest: d.clone(),
            });
        }
        if root.symlink_metadata().is_ok() {
            return Err(PreflightError::TargetExists(root));
        }
        probe_writable(&dc)?;
        let vol = wrangle_io::volume_id(&dc).map_err(|error| PreflightError::Io {
            path: d.clone(),
            error,
        })?;
        by_volume.entry(vol).or_default().push(dc.clone());
        roots.push(root);
    }

    // Free space per volume: every destination on it needs a full copy.
    // Margin: 1 % plus 64 MiB for reports/MHL later.
    let need_one = total + total / 100 + (64 << 20);
    for dests in by_volume.values() {
        let need = need_one * dests.len() as u64;
        let have = wrangle_io::free_space(&dests[0]).map_err(|error| PreflightError::Io {
            path: dests[0].clone(),
            error,
        })?;
        if have < need {
            return Err(PreflightError::NoSpace {
                path: dests[0].clone(),
                need,
                have,
            });
        }
    }

    let mut warnings = Vec::new();
    for dests in by_volume.into_values() {
        if dests.len() > 1 {
            warnings.push(Warning::SameVolume {
                destinations: dests,
            });
        }
    }
    if !scan.symlinks.is_empty() {
        warnings.push(Warning::SymlinksSkipped {
            count: scan.symlinks.len(),
        });
    }
    let zero = scan.files.iter().filter(|f| f.size == 0).count();
    if zero > 0 {
        warnings.push(Warning::ZeroByteFiles { count: zero });
    }
    Ok(Plan { roots, warnings })
}

/// Writes and deletes a probe file (plan §5.1).
fn probe_writable(dir: &Path) -> Result<(), PreflightError> {
    let p = dir.join(format!(".wrangle-probe-{}", std::process::id()));
    let err = |error| PreflightError::NotWritable {
        path: dir.to_path_buf(),
        error,
    };
    // Only ever delete the probe if we created it.
    let mut w = wrangle_io::DestWriter::create_new(&p).map_err(err)?;
    let res = w
        .write_all(b"wrangle write probe")
        .and_then(|_| w.finish().map(|_| ()));
    let removed = std::fs::remove_file(&p);
    res.and(removed).map_err(err)
}
