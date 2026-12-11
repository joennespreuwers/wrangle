//! Checks that run before a single byte is written (plan §5.1).

use crate::io::Io;
use crate::names::{self, FsFamily, Host};
use crate::scan::Scan;
use crate::{ExistingFolder, JobSpec};
use serde::Serialize;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use wrangle_io::{same_physical, DeviceSet, FsType, PhysicalDevice};

#[derive(Debug, thiserror::Error)]
pub enum PreflightError {
    #[error("cannot scan source: {0}")]
    Scan(std::io::Error),
    #[error("no destinations given")]
    NoDestinations,
    #[error("source has no folder name to copy into the destination: {0}. Give the card a name (--name)")]
    SourceHasNoName(PathBuf),
    #[error("{0}")]
    BadCardName(String),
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
    #[error("names on the source cannot be stored on {dest} ({fs}):\n{details}")]
    IllegalNames {
        dest: PathBuf,
        fs: FsFamily,
        details: String,
    },
    #[error("names on the source would collide on {dest}:\n{details}")]
    NameCollisions { dest: PathBuf, details: String },
    #[error("{} file(s) are larger than {fs} allows (4 GiB - 1) on {dest}: {}", files.len(), shown(files))]
    TooLarge {
        dest: PathBuf,
        fs: FsFamily,
        files: Vec<PathBuf>,
    },
    #[error("cannot merge into {path}: {reason}")]
    MergeConflict { path: PathBuf, reason: String },
    #[error("bad destination subfolder {0:?}: it must be a relative path of plain folder names")]
    BadSubfolder(PathBuf),
    #[error("the source's MHL history cannot be read: {0}")]
    SourceHistory(String),
    #[error("cannot read destination {path}: {error}")]
    Io {
        path: PathBuf,
        error: std::io::Error,
    },
}

impl PreflightError {
    /// Stable machine-readable name (API, `--json`).
    pub fn kind(&self) -> &'static str {
        match self {
            PreflightError::Scan(_) => "scan",
            PreflightError::NoDestinations => "no_destinations",
            PreflightError::SourceHasNoName(_) => "source_has_no_name",
            PreflightError::BadCardName(_) => "bad_card_name",
            PreflightError::DestinationMissing(_) => "destination_missing",
            PreflightError::DuplicateDestination(_) => "duplicate_destination",
            PreflightError::Nested { .. } => "nested",
            PreflightError::TargetExists(_) => "target_exists",
            PreflightError::NotWritable { .. } => "not_writable",
            PreflightError::NoSpace { .. } => "no_space",
            PreflightError::IllegalNames { .. } => "illegal_names",
            PreflightError::NameCollisions { .. } => "name_collisions",
            PreflightError::TooLarge { .. } => "too_large",
            PreflightError::MergeConflict { .. } => "merge_conflict",
            PreflightError::BadSubfolder(_) => "bad_subfolder",
            PreflightError::SourceHistory(_) => "source_history",
            PreflightError::Io { .. } => "io",
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Warning {
    /// Destinations on one physical device (same volume, same APFS
    /// container, same disk or same server): they count as ONE copy.
    SameDevice { destinations: Vec<PathBuf> },
    /// A destination on the source's own physical device is not a backup.
    DestinationOnSourceDevice { destination: PathBuf },
    /// The physical device of a path could not be identified; it counts as
    /// the same device as any other unknown one.
    UnknownDevice { path: PathBuf, reason: String },
    /// The card carries MHL history: every file is checked against it.
    SourceHistory {
        folders: Vec<String>,
        /// Algorithms added to the job so every recorded hash can be checked.
        added_algos: Vec<String>,
    },
    /// Files listed in the card's MHL history that are not on the card.
    MissingFromHistory { count: usize, examples: Vec<String> },
    /// A card with exactly these contents was offloaded before.
    AlreadyOffloaded { jobs: Vec<String> },
    /// An MHL could not be written on a destination.
    MhlNotWritten { destination: usize, reason: String },
    /// A drive became very slow, or stopped responding, during the job.
    /// Raised at most once per drive and run. Since 1.1.
    SlowDrive {
        /// `null`: the source.
        destination: Option<usize>,
        path: PathBuf,
        stage: crate::Stage,
        /// Over the last stretch. 0: nothing moved at all.
        bytes_per_sec: f64,
        /// Its speed earlier in this stage, when that was clearly higher.
        usual_bytes_per_sec: Option<f64>,
    },
    /// Symlinks on the source are not followed or copied.
    SymlinksSkipped { count: usize },
    /// Zero-byte files are often a camera fault (plan §5.2).
    ZeroByteFiles { count: usize },
    /// The card folder already exists on a destination: Wrangle copies into
    /// it, re-hashing the files already there instead of trusting them.
    Merging {
        root: PathBuf,
        existing_files: usize,
    },
}

pub(crate) struct Plan {
    /// `<dest>/<subfolder>/<card name>` per destination, in input order.
    pub roots: Vec<PathBuf>,
    /// Per destination: per scanned file, is it already there (merge)?
    /// Empty when the destination folder is new.
    pub preexisting: Vec<Vec<bool>>,
    pub warnings: Vec<Warning>,
}

fn canon(p: &Path) -> Result<PathBuf, PreflightError> {
    std::fs::canonicalize(p).map_err(|error| PreflightError::Io {
        path: p.to_path_buf(),
        error,
    })
}

fn shown(files: &[PathBuf]) -> String {
    let mut v: Vec<String> = files
        .iter()
        .take(10)
        .map(|p| p.display().to_string())
        .collect();
    if files.len() > 10 {
        v.push(format!("… and {} more", files.len() - 10));
    }
    v.join(", ")
}

/// Name-rule family for a detected filesystem.
pub(crate) fn family(fs: &FsType) -> FsFamily {
    match fs {
        FsType::Apfs => FsFamily::Apfs,
        FsType::Hfs => FsFamily::HfsPlus,
        FsType::Exfat => FsFamily::ExFat,
        FsType::Fat => FsFamily::Fat32,
        FsType::Ntfs => FsFamily::Ntfs,
        FsType::Ext4 => FsFamily::Ext4,
        FsType::Smb => FsFamily::Smb,
        FsType::Nfs | FsType::Other(_) => FsFamily::Unknown,
    }
}

/// Destination name rules, collisions and file size limits (plan §5.1).
fn check_names(
    io: &dyn Io,
    dc: &Path,
    root: &Path,
    subfolder: &Path,
    card_name: Option<&str>,
    scan: &Scan,
) -> Result<(), PreflightError> {
    let fs = io
        .filesystem(dc)
        .map(|t| family(&t))
        .unwrap_or(FsFamily::Unknown);
    let mut issues = Vec::new();
    if let Some(n) = card_name {
        if let Err(problem) = names::check_name(OsStr::new(n), fs) {
            return Err(PreflightError::BadCardName(format!(
                "card name {n:?} cannot be used on {} ({fs}): {problem}",
                dc.display()
            )));
        }
    }
    for c in subfolder.components() {
        if let Err(problem) = names::check_name(c.as_os_str(), fs) {
            issues.push(names::NameIssue {
                path: PathBuf::from(c.as_os_str()),
                problem,
            });
        }
    }
    if !issues.is_empty() {
        return Err(PreflightError::IllegalNames {
            dest: dc.to_path_buf(),
            fs,
            details: names::describe_name_issues(&issues, fs),
        });
    }
    let rels: Vec<PathBuf> = scan
        .files
        .iter()
        .map(|f| f.rel.clone())
        .chain(scan.dirs.iter().cloned())
        .collect();
    let issues = names::check_paths(root, &rels, fs, Host::current(false));
    if !issues.is_empty() {
        return Err(PreflightError::IllegalNames {
            dest: dc.to_path_buf(),
            fs,
            details: names::describe_name_issues(&issues, fs),
        });
    }
    let collisions = names::find_collisions(&rels, fs.usually_case_insensitive());
    if !collisions.is_empty() {
        return Err(PreflightError::NameCollisions {
            dest: dc.to_path_buf(),
            details: names::describe_collisions(&collisions),
        });
    }
    let big: Vec<PathBuf> = scan
        .files
        .iter()
        .filter(|f| names::file_too_large(f.size, fs))
        .map(|f| f.rel.clone())
        .collect();
    if !big.is_empty() {
        return Err(PreflightError::TooLarge {
            dest: dc.to_path_buf(),
            fs,
            files: big,
        });
    }
    Ok(())
}

pub(crate) fn preflight(
    spec: &JobSpec,
    scan: &Scan,
    total: u64,
    io: &dyn Io,
) -> Result<Plan, PreflightError> {
    if spec.destinations.is_empty() {
        return Err(PreflightError::NoDestinations);
    }
    let source = canon(&spec.source)?;
    let name = match &spec.card_name {
        Some(n) => {
            crate::naming::check_card_name(n).map_err(PreflightError::BadCardName)?;
            n.into()
        }
        None => source
            .file_name()
            .ok_or_else(|| PreflightError::SourceHasNoName(source.clone()))?
            .to_owned(),
    };

    if !spec.subfolders.is_empty() && spec.subfolders.len() != spec.destinations.len() {
        return Err(PreflightError::BadSubfolder(PathBuf::from(format!(
            "{} subfolders for {} destinations",
            spec.subfolders.len(),
            spec.destinations.len()
        ))));
    }
    for sub in std::iter::once(&spec.subfolder).chain(&spec.subfolders) {
        if sub.is_absolute()
            || sub
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(PreflightError::BadSubfolder(sub.clone()));
        }
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut roots = Vec::new();
    // Per volume: (destination, bytes it still needs).
    let mut by_volume: HashMap<u64, Vec<(PathBuf, u64)>> = HashMap::new();
    let mut preexisting = Vec::new();
    let mut warnings = Vec::new();

    for (di, d) in spec.destinations.iter().enumerate() {
        let sub = spec.subfolder_for(di);
        if !d.is_dir() {
            return Err(PreflightError::DestinationMissing(d.clone()));
        }
        let dc = canon(d)?;
        if seen.contains(&dc) {
            return Err(PreflightError::DuplicateDestination(d.clone()));
        }
        seen.push(dc.clone());
        let mut root = dc.join(sub).join(&name);
        if root.starts_with(&source) || source.starts_with(&dc) {
            return Err(PreflightError::Nested {
                src: source.clone(),
                dest: d.clone(),
            });
        }
        let mut existing = Vec::new();
        if root.symlink_metadata().is_ok() {
            match spec.existing {
                ExistingFolder::Fail => return Err(PreflightError::TargetExists(root)),
                ExistingFolder::Suffix => root = free_suffix(&root),
                ExistingFolder::Merge => {
                    existing = merge_check(&root, scan)?;
                    let n = existing.iter().filter(|&&e| e).count();
                    warnings.push(Warning::Merging {
                        root: root.clone(),
                        existing_files: n,
                    });
                }
            }
        }
        let need: u64 = scan
            .files
            .iter()
            .enumerate()
            .filter(|(i, _)| !existing.get(*i).copied().unwrap_or(false))
            .map(|(_, f)| f.size)
            .sum();
        preexisting.push(existing);
        check_names(io, &dc, &root, sub, spec.card_name.as_deref(), scan)?;
        probe_writable(&dc)?;
        let vol = wrangle_io::volume_id(&dc).map_err(|error| PreflightError::Io {
            path: d.clone(),
            error,
        })?;
        by_volume.entry(vol).or_default().push((dc.clone(), need));
        roots.push(root);
    }

    // Free space per volume: every destination on it needs a full copy of
    // what it doesn't hold yet. Margin: 1 % plus 64 MiB for reports/MHL.
    let _ = total;
    for dests in by_volume.values() {
        let need: u64 = dests.iter().map(|(_, n)| n + n / 100 + (64 << 20)).sum();
        let first = &dests[0].0;
        let have = wrangle_io::free_space(first).map_err(|error| PreflightError::Io {
            path: first.clone(),
            error,
        })?;
        if have < need {
            return Err(PreflightError::NoSpace {
                path: first.clone(),
                need,
                have,
            });
        }
    }

    // Physical devices: same volume always means same device.
    let lookup = |p: &Path, warnings: &mut Vec<Warning>| -> Option<DeviceSet> {
        match io.devices(p) {
            Ok(set) => {
                if set.has_unknown() {
                    let hint = set.iter().find_map(|d| match d {
                        PhysicalDevice::VirtualDisk { hint } => Some(hint),
                        _ => None,
                    });
                    warnings.push(Warning::UnknownDevice {
                        path: p.to_path_buf(),
                        reason: match hint {
                            Some(h) => format!("a virtual disk, not a drive of its own: {h}"),
                            None => "the drive did not report an identity".into(),
                        },
                    });
                }
                Some(set)
            }
            Err(e) => {
                warnings.push(Warning::UnknownDevice {
                    path: p.to_path_buf(),
                    reason: e.to_string(),
                });
                None
            }
        }
    };
    let src_dev = lookup(&source, &mut warnings);
    let dev: Vec<Option<DeviceSet>> = seen.iter().map(|d| lookup(d, &mut warnings)).collect();
    let vols: Vec<Option<u64>> = seen.iter().map(|d| wrangle_io::volume_id(d).ok()).collect();
    let same = |a: usize, b: usize| {
        (vols[a].is_some() && vols[a] == vols[b])
            || matches!((&dev[a], &dev[b]), (Some(x), Some(y)) if same_physical(x, y))
    };
    let mut grouped = vec![false; seen.len()];
    for a in 0..seen.len() {
        if grouped[a] {
            continue;
        }
        let group: Vec<usize> = (a..seen.len())
            .filter(|&b| !grouped[b] && same(a, b))
            .collect();
        if group.len() > 1 {
            for &g in &group {
                grouped[g] = true;
            }
            warnings.push(Warning::SameDevice {
                destinations: group.iter().map(|&g| seen[g].clone()).collect(),
            });
        }
    }
    if let Some(src) = &src_dev {
        for (i, d) in dev.iter().enumerate() {
            if matches!(d, Some(set) if same_physical(src, set)) {
                warnings.push(Warning::DestinationOnSourceDevice {
                    destination: seen[i].clone(),
                });
            }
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
    Ok(Plan {
        roots,
        preexisting,
        warnings,
    })
}

/// `<card>_2`, `<card>_3`, … : the first name that doesn't exist.
fn free_suffix(root: &Path) -> PathBuf {
    let name = root.file_name().unwrap_or_default().to_string_lossy();
    (2..)
        .map(|n| root.with_file_name(format!("{name}_{n}")))
        .find(|p| p.symlink_metadata().is_err())
        .expect("a free name")
}

/// Merging into an existing card folder: which scanned files are already
/// there. Refuses when something on the destination has the wrong type (a
/// folder where the card has a file, or the reverse).
fn merge_check(root: &Path, scan: &Scan) -> Result<Vec<bool>, PreflightError> {
    let conflict = |path: PathBuf, reason: &str| PreflightError::MergeConflict {
        path,
        reason: reason.to_string(),
    };
    if !root.is_dir() {
        return Err(conflict(root.to_path_buf(), "it is not a folder"));
    }
    for d in &scan.dirs {
        let p = root.join(d);
        if let Ok(m) = p.symlink_metadata() {
            if !m.is_dir() {
                return Err(conflict(p, "the card has a folder here"));
            }
        }
    }
    scan.files
        .iter()
        .map(|f| {
            let p = root.join(&f.rel);
            match p.symlink_metadata() {
                Ok(m) if m.is_file() => Ok(true),
                Ok(_) => Err(conflict(p, "the card has a file here")),
                Err(_) => Ok(false),
            }
        })
        .collect()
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

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let w = self;
        let list = |v: &[PathBuf]| {
            v.iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let s = match w {
            Warning::SameDevice { destinations } => format!(
                "these destinations are on ONE physical drive and count as one copy: {}",
                list(destinations)
            ),
            Warning::DestinationOnSourceDevice { destination } => format!(
                "{} is on the same physical device as the source: it is not a backup",
                destination.display()
            ),
            Warning::UnknownDevice { path, reason } => format!(
            "cannot identify the physical drive of {} ({reason}): it may not count as a separate copy \
             for SAFE TO FORMAT",
            path.display()
        ),
            Warning::SymlinksSkipped { count } => {
                format!("{count} symlink(s) on the source are not followed or copied")
            }
            Warning::ZeroByteFiles { count } => {
                format!("{count} zero-byte file(s) on the source: often a camera fault, check them")
            }
            Warning::Merging {
                root,
                existing_files,
            } => format!(
                "{} already exists: copying into it; {existing_files} file(s) already there \
                 will be re-read and compared, never overwritten",
                root.display()
            ),
            Warning::SourceHistory {
                folders,
                added_algos,
            } => {
                let mut s = format!(
                "the source has MHL history ({}): every file is checked against every recorded hash",
                folders.join(", ")
            );
                if !added_algos.is_empty() {
                    s.push_str(&format!("; also computing {}", added_algos.join(", ")));
                }
                s
            }
            Warning::MissingFromHistory { count, examples } => format!(
                "{count} file(s) in the source's MHL history are not on the source: {}",
                examples.join(", ")
            ),
            Warning::MhlNotWritten {
                destination,
                reason,
            } => format!("no MHL written on destination {destination}: {reason}"),
            Warning::SlowDrive {
                path,
                bytes_per_sec,
                usual_bytes_per_sec,
                ..
            } => {
                let path = path.display();
                let mb = |b: f64| format!("{:.1} MB/s", b / 1e6);
                let what = match usual_bytes_per_sec {
                    _ if *bytes_per_sec < 1e3 => {
                        format!("{path} has stopped responding. The job waits for it")
                    }
                    Some(u) => format!(
                        "{path} has become very slow: {}, it was {}. It slows down the whole job",
                        mb(*bytes_per_sec),
                        mb(*u)
                    ),
                    None => format!(
                        "{path} is very slow: {}. It slows down the whole job",
                        mb(*bytes_per_sec)
                    ),
                };
                format!(
                    "{what}. Check its cable, port and temperature; you can pause, reconnect it \
                     and resume"
                )
            }
            Warning::AlreadyOffloaded { jobs } => format!(
            "a card with exactly these contents was already offloaded (job {}): check it is not \
             a card that should have been formatted",
            jobs.join(", ")
        ),
        };
        f.write_str(&s)
    }
}
