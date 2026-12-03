//! The Wrangle offload engine.
//!
//! Phase 0 scope: one source folder → N destinations, xxh64, uncached
//! readback, full flush, temp + no-replace rename. The engine is a library
//! that reports progress through [`Event`]s, so the CLI today and the daemon
//! later drive exactly the same code (plan §2).

mod copy;
pub mod names;
mod preflight;
mod scan;
mod verify;

pub use preflight::{PreflightError, Warning};
pub use scan::{ScanEntry, DEFAULT_IGNORE};

use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::{CacheBypass, SyncMethod};

/// Verification mode (plan §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifyMode {
    /// Uncached readback of every destination file.
    Dest,
    /// `Dest` plus an independent uncached second read of the source.
    SourceDest,
    /// Hash during copy only. Never counts as verified.
    Inline,
}

impl std::str::FromStr for VerifyMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "dest" => Ok(VerifyMode::Dest),
            "source+dest" | "source-dest" => Ok(VerifyMode::SourceDest),
            "inline" => Ok(VerifyMode::Inline),
            _ => Err(format!("unknown mode '{s}' (dest, source+dest, inline)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSpec {
    /// The folder to offload (e.g. a mounted card `/Volumes/A001`).
    pub source: PathBuf,
    /// Parent folders; the source is copied into `<dest>/<source name>/`.
    pub destinations: Vec<PathBuf>,
    pub mode: VerifyMode,
    pub algo: HashAlgo,
    /// File/dir names skipped as OS junk. Matched on the final path component;
    /// a trailing `*` is a prefix match.
    pub ignore: Vec<String>,
    /// Size of each I/O buffer.
    pub chunk_size: usize,
    /// Number of I/O buffers (bounds memory: `chunk_size * buffers`).
    pub buffers: usize,
}

impl JobSpec {
    pub fn new(source: impl Into<PathBuf>, destinations: Vec<PathBuf>) -> Self {
        JobSpec {
            source: source.into(),
            destinations,
            mode: VerifyMode::SourceDest,
            algo: HashAlgo::Xxh64,
            ignore: DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect(),
            chunk_size: 8 << 20,
            buffers: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Scan,
    Preflight,
    Copy,
    Verify,
    Done,
}

/// Progress and results, in order. Throttled where it matters.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Stage {
        stage: Stage,
    },
    Scanned {
        files: usize,
        bytes: u64,
        ignored: usize,
    },
    Warning {
        warning: Warning,
    },
    Progress {
        stage: Stage,
        done_bytes: u64,
        total_bytes: u64,
    },
    FileFailed {
        path: String,
        destination: Option<usize>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum DestStatus {
    /// Not reached (job stopped earlier, or source read failed).
    Pending,
    /// Written, flushed and renamed; not read back (inline mode).
    Copied,
    /// Uncached readback hash equals the source hash.
    Verified,
    Failed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct DestFile {
    pub status: DestStatus,
    pub hash: Option<Digest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileResult {
    /// Path relative to the source root (lossy UTF-8 for display).
    pub path: String,
    pub size: u64,
    /// Hash of the bytes streamed to the destinations.
    pub source_hash: Option<Digest>,
    /// Second, independent source read (`source+dest` only).
    pub source_verify_hash: Option<Digest>,
    /// Source-side failure (read error, changed during copy, unstable reads).
    pub source_error: Option<String>,
    pub destinations: Vec<DestFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DestinationResult {
    /// Where the source was copied to: `<dest>/<source name>`.
    pub root: PathBuf,
    pub sync_method: Option<SyncMethod>,
    pub bytes_written: u64,
    pub verified_files: usize,
    pub failed_files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every file verified on every destination (and on the source, in
    /// `source+dest`).
    Verified,
    /// Every file copied, nothing failed, but `inline` mode: not verified.
    CopiedUnverified,
    /// At least one file failed somewhere.
    Failed,
}

impl Outcome {
    /// CLI exit code (plan §7.1).
    pub fn exit_code(self) -> i32 {
        match self {
            Outcome::Verified | Outcome::CopiedUnverified => 0,
            Outcome::Failed => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Timings {
    #[serde(with = "secs")]
    pub copy: Duration,
    #[serde(with = "secs")]
    pub verify: Duration,
}

mod secs {
    use serde::Serializer;
    use std::time::Duration;
    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(d.as_secs_f64())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobReport {
    pub wrangle_version: &'static str,
    pub source: PathBuf,
    pub mode: VerifyMode,
    pub algo: HashAlgo,
    pub outcome: Outcome,
    pub total_bytes: u64,
    pub files: Vec<FileResult>,
    pub destinations: Vec<DestinationResult>,
    /// Paths skipped as OS junk (relative to the source).
    pub ignored: Vec<String>,
    /// Symlinks found on the source; not followed, not copied (plan §5.2).
    pub symlinks: Vec<String>,
    pub warnings: Vec<Warning>,
    /// How verification reads bypassed the page cache.
    pub cache_bypass: Vec<CacheBypass>,
    pub timings: Timings,
}

/// Runs a whole job: scan, preflight, copy, verify.
///
/// Returns `Err` only when preflight refuses the job; nothing has been
/// written in that case. Every other problem is recorded per file in the
/// report, and `report.outcome` says whether the job succeeded.
pub fn run(spec: &JobSpec, on_event: &mut dyn FnMut(&Event)) -> Result<JobReport, PreflightError> {
    on_event(&Event::Stage { stage: Stage::Scan });
    let scan = scan::scan(&spec.source, &spec.ignore).map_err(PreflightError::Scan)?;
    let total_bytes: u64 = scan.files.iter().map(|f| f.size).sum();
    on_event(&Event::Scanned {
        files: scan.files.len(),
        bytes: total_bytes,
        ignored: scan.ignored.len(),
    });

    on_event(&Event::Stage {
        stage: Stage::Preflight,
    });
    let plan = preflight::preflight(spec, &scan, total_bytes)?;
    for w in &plan.warnings {
        on_event(&Event::Warning { warning: w.clone() });
    }

    on_event(&Event::Stage { stage: Stage::Copy });
    let copy = copy::copy(spec, &scan, &plan, total_bytes, on_event);

    on_event(&Event::Stage {
        stage: Stage::Verify,
    });
    let verified = verify::verify(spec, &scan, &plan, copy, total_bytes, on_event);

    on_event(&Event::Stage { stage: Stage::Done });
    let lossy = |p: &PathBuf| p.to_string_lossy().into_owned();
    Ok(JobReport {
        wrangle_version: env!("CARGO_PKG_VERSION"),
        source: spec.source.clone(),
        mode: spec.mode,
        algo: spec.algo,
        outcome: verified.outcome,
        total_bytes,
        files: verified.files,
        destinations: verified.destinations,
        ignored: scan.ignored.iter().map(lossy).collect(),
        symlinks: scan.symlinks.iter().map(lossy).collect(),
        warnings: plan.warnings,
        cache_bypass: verified.cache_bypass,
        timings: Timings {
            copy: verified.copy_time,
            verify: verified.verify_time,
        },
    })
}

/// Throttles progress events to ~10 Hz.
pub(crate) struct Throttle {
    last: std::time::Instant,
}

impl Throttle {
    pub fn new() -> Self {
        Throttle {
            last: std::time::Instant::now() - Duration::from_secs(1),
        }
    }
    pub fn ready(&mut self) -> bool {
        if self.last.elapsed() >= Duration::from_millis(100) {
            self.last = std::time::Instant::now();
            true
        } else {
            false
        }
    }
}
