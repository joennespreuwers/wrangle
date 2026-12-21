//! The Wrangle offload engine.
//!
//! One source folder → N destinations: read once, write everywhere, flush,
//! rename into place, then verify with uncached reads. Every state change is
//! recorded in a crash-safe [`journal`] before the next step, so a job can be
//! paused, survive a crash or a yanked cable, and be resumed.
//!
//! The engine is a library that reports progress through [`Event`]s, so the
//! CLI today and the daemon later drive exactly the same code (plan §2).

mod copy;
mod engine;
pub mod io;
pub mod journal;
mod mhl;
pub mod names;
pub mod naming;
mod preflight;
mod safe;
mod scan;
mod speed;
mod verify;
mod verify_folder;

pub use engine::{preview, resume, resume_moved, start, Moved, Preview};
pub use mhl::chain_grew_from;
pub use preflight::{PreflightError, Warning};
pub use safe::SafeToFormat;
pub use scan::{ScanEntry, DEFAULT_IGNORE};
pub use speed::SlowDrive;
pub use verify_folder::{verify_folder, verify_folder_until, FolderVerifyReport};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::{CacheBypass, SyncMethod};

/// Verification mode (plan §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum VerifyMode {
    /// Uncached readback of every destination file.
    Dest,
    /// `Dest` plus an independent uncached second read of the source.
    SourceDest,
    /// Hash during copy only. Never counts as verified.
    Inline,
}

impl VerifyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VerifyMode::Dest => "dest",
            VerifyMode::SourceDest => "source+dest",
            VerifyMode::Inline => "inline",
        }
    }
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

/// What to do when `<dest>/<subfolder>/<card>` already exists (plan §5.1).
/// Wrangle never overwrites a file, whatever the policy.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ExistingFolder {
    /// Copy into it. Files already there with the same name are not written
    /// again: they count as verified only once an uncached re-hash matches
    /// the source. A different file with the same name fails (it is never
    /// overwritten).
    #[default]
    Merge,
    /// Copy into `<card>_2` (or the next free number) instead.
    Suffix,
    /// Refuse the job.
    Fail,
}

impl ExistingFolder {
    pub fn as_str(self) -> &'static str {
        match self {
            ExistingFolder::Merge => "merge",
            ExistingFolder::Suffix => "suffix",
            ExistingFolder::Fail => "fail",
        }
    }
}

impl std::str::FromStr for ExistingFolder {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "merge" => Ok(ExistingFolder::Merge),
            "suffix" => Ok(ExistingFolder::Suffix),
            "fail" => Ok(ExistingFolder::Fail),
            _ => Err(format!("unknown policy '{s}' (merge, suffix, fail)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSpec {
    /// The folder to offload (e.g. a mounted card `/Volumes/A001`).
    pub source: PathBuf,
    /// Copy only these files and folders (with everything in them), relative
    /// to `source`, at the same place in the card folder. Empty: everything.
    /// A selection never makes the card SAFE TO FORMAT.
    pub selection: Vec<PathBuf>,
    /// Parent folders; the source is copied into `<dest>/<card name>/`.
    pub destinations: Vec<PathBuf>,
    /// Name of the card folder on every destination. `None`: the source
    /// folder's own name, which for many cards says nothing (`Untitled`).
    pub card_name: Option<String>,
    pub mode: VerifyMode,
    /// Hash algorithms computed from the copy stream. The first one is used
    /// for verification; the others are recorded (MHL, reports). If the
    /// card's own MHL history only has other formats, those are added.
    pub algos: Vec<HashAlgo>,
    /// Verified copies on distinct physical devices needed before the card
    /// is SAFE TO FORMAT (plan §3.7).
    pub min_copies: usize,
    /// Also write a legacy MHL 1.1 file on each destination.
    pub legacy_mhl: bool,
    /// Folders created between each destination and the card folder, e.g.
    /// `Feature/20261203_Day03/A` from tokens (plan §4). Relative, plain
    /// names only. The card's own structure below it is never changed.
    pub subfolder: PathBuf,
    /// Per-destination subfolders, in destination order, when they differ
    /// (a template using `{dest_name}`). Empty: `subfolder` for all.
    pub subfolders: Vec<PathBuf>,
    /// Token values used for naming (production, camera, reel, …), kept for
    /// reports.
    pub tokens: std::collections::BTreeMap<String, String>,
    /// When the card folder already exists on a destination.
    pub existing: ExistingFolder,
    /// Initials of whoever signs off on counting drives that report no
    /// identity as separate physical devices for SAFE TO FORMAT (plan
    /// §3.7). Recorded in the report. `None`: unknown drives count as one.
    pub unknown_devices_sign_off: Option<String>,
    /// File/dir names skipped as OS junk. Matched on the final path component;
    /// a trailing `*` is a prefix match.
    pub ignore: Vec<String>,
    /// Report formats the caller writes when the job ends (`txt`, `csv`,
    /// `json`), kept in the journal so a resume, or a daemon that restarted
    /// before writing them, writes the same ones. `None`: not recorded.
    pub report_formats: Option<Vec<String>>,
    /// Size of each I/O buffer.
    pub chunk_size: usize,
    /// Number of I/O buffers (bounds memory: `chunk_size * buffers`).
    pub buffers: usize,
}

impl JobSpec {
    /// The subfolder for destination `d`.
    pub fn subfolder_for(&self, d: usize) -> &std::path::Path {
        self.subfolders.get(d).unwrap_or(&self.subfolder)
    }

    pub fn new(source: impl Into<PathBuf>, destinations: Vec<PathBuf>) -> Self {
        JobSpec {
            source: source.into(),
            selection: Vec::new(),
            destinations,
            card_name: None,
            mode: VerifyMode::SourceDest,
            algos: vec![HashAlgo::Xxh64],
            min_copies: 2,
            legacy_mhl: false,
            subfolder: PathBuf::new(),
            subfolders: Vec::new(),
            tokens: Default::default(),
            existing: ExistingFolder::Merge,
            unknown_devices_sign_off: None,
            ignore: DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect(),
            report_formats: None,
            chunk_size: 8 << 20,
            buffers: 16,
        }
    }
}

/// Runtime options that are not part of the job itself.
#[derive(Clone)]
pub struct RunOptions {
    pub io: io::SharedIo,
    pub control: JobControl,
    /// First retry delay for source read errors; doubles each retry.
    pub retry_backoff: Duration,
    /// Id for a new job ([`start`]). `None`: a fresh one is generated. The
    /// daemon sets it so clients know the id before scan and preflight.
    pub job_id: Option<String>,
    /// When to warn that a drive has become very slow.
    pub slow_drive: SlowDrive,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            io: Arc::new(io::RealIo),
            control: JobControl::new(),
            retry_backoff: Duration::from_millis(500),
            job_id: None,
            slow_drive: SlowDrive::default(),
        }
    }
}

/// Pause or cancel a running job from another thread (e.g. a Ctrl-C handler).
/// The engine stops at the next buffer boundary.
#[derive(Clone, Default)]
pub struct JobControl(Arc<AtomicU8>);

const RUN: u8 = 0;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }
    /// Stop as soon as possible; the job stays resumable.
    pub fn pause(&self) {
        let _ = self
            .0
            .compare_exchange(RUN, PAUSE, Ordering::SeqCst, Ordering::SeqCst);
    }
    /// Stop as soon as possible; the job is marked cancelled.
    pub fn cancel(&self) {
        self.0.store(CANCEL, Ordering::SeqCst);
    }
    pub(crate) fn stop_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst) != RUN
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == CANCEL
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    /// Refused before anything was written.
    #[error(transparent)]
    Preflight(#[from] PreflightError),
    #[error("journal error: {0}")]
    Journal(#[from] rusqlite::Error),
    #[error("no such job: {0}")]
    NotFound(String),
    #[error("cannot resume: {0}")]
    CannotResume(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Scan,
    Preflight,
    Copy,
    Verify,
    Done,
}

/// Progress and results, in order. Throttled where it matters.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Job {
        job_id: String,
        resumed: bool,
    },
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
    /// Something went wrong and is being retried.
    Retry {
        path: String,
        destination: Option<usize>,
        attempt: u32,
        reason: String,
    },
    /// A destination dropped out (unplugged, full). The others continue.
    DestinationUnavailable {
        destination: usize,
        reason: String,
    },
    /// The job stopped and can be resumed.
    Paused {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum DestStatus {
    /// Not written yet (job stopped, destination unavailable, or source failed).
    Pending,
    /// Written, flushed and renamed; not read back (yet, or inline mode).
    Copied,
    /// Uncached readback hash equals the source hash.
    Verified,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DestFile {
    pub status: DestStatus,
    pub hash: Option<Digest>,
    /// The file was already at the destination (merge): not written by this
    /// job, verified by re-hashing it.
    pub already_present: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileResult {
    /// Path relative to the source root (lossy UTF-8 for display).
    pub path: String,
    pub size: u64,
    /// Hash of the bytes streamed to the destinations.
    pub source_hash: Option<Digest>,
    /// Second, independent source read (`source+dest` only).
    pub source_verify_hash: Option<Digest>,
    /// The job's other algorithms, from the same copy stream.
    pub other_hashes: Vec<Digest>,
    /// Source-side failure (read error, changed during copy, unstable reads,
    /// mismatch with the card's own MHL history).
    pub source_error: Option<String>,
    pub destinations: Vec<DestFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DestinationState {
    Active,
    Lost,
    Full,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DestinationResult {
    /// Where the source was copied to: `<dest>/<source name>`.
    pub root: PathBuf,
    pub state: DestinationState,
    pub reason: Option<String>,
    pub sync_method: Option<SyncMethod>,
    /// MHL files written on this destination (ASC MHL generations, and the
    /// legacy MHL 1.1 file if asked for), relative to `root`.
    pub mhl: Vec<String>,
    /// Physical devices behind this destination (plan §3.7).
    pub devices: Vec<wrangle_io::PhysicalDevice>,
    pub bytes_written: u64,
    pub verified_files: usize,
    pub failed_files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every file verified on every destination (and on the source, in
    /// `source+dest`).
    Verified,
    /// Every file copied, nothing failed, but `inline` mode: not verified.
    CopiedUnverified,
    /// Nothing failed, but some work is missing (a destination is lost or
    /// full). Resume to finish.
    Partial,
    /// Stopped (paused, interrupted, source lost). Resume to finish.
    Paused,
    Cancelled,
    /// At least one file failed somewhere.
    Failed,
}

impl Outcome {
    /// CLI exit code (plan §7.1).
    pub fn exit_code(self) -> i32 {
        match self {
            Outcome::Verified | Outcome::CopiedUnverified => 0,
            Outcome::Partial => 2,
            Outcome::Failed => 3,
            Outcome::Paused | Outcome::Cancelled => 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Timings {
    /// Seconds.
    #[serde(with = "secs")]
    #[schemars(with = "f64")]
    pub copy: Duration,
    /// Seconds.
    #[serde(with = "secs")]
    #[schemars(with = "f64")]
    pub verify: Duration,
}

mod secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;
    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(d.as_secs_f64())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let v = f64::deserialize(d)?;
        Ok(Duration::try_from_secs_f64(v.max(0.0)).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct JobReport {
    pub job_id: String,
    pub wrangle_version: String,
    pub source: PathBuf,
    /// The card folder's name, when it was given instead of taken from the
    /// source.
    #[serde(default)]
    pub card_name: Option<String>,
    /// The files and folders that were asked for, relative to the source,
    /// when only a part of it was copied. Empty: everything. Since 1.3.
    #[serde(default)]
    pub selection: Vec<String>,
    pub mode: VerifyMode,
    pub algos: Vec<HashAlgo>,
    pub outcome: Outcome,
    /// The SAFE TO FORMAT verdict, with the reasons when it is not safe.
    pub safe_to_format: SafeToFormat,
    /// MHL histories found on the source (relative folders); every file in
    /// them was checked against all recorded hashes.
    pub source_histories: Vec<String>,
    /// When the job was created and when this run ended (Unix seconds).
    pub created_unix: i64,
    pub finished_unix: i64,
    /// Token values the job was named with.
    pub tokens: std::collections::BTreeMap<String, String>,
    /// Why the job is paused or cancelled, if it is.
    pub reason: Option<String>,
    pub total_bytes: u64,
    pub files: Vec<FileResult>,
    pub destinations: Vec<DestinationResult>,
    /// Paths skipped as OS junk (relative to the source).
    pub ignored: Vec<String>,
    /// Symlinks found on the source; not followed, not copied (plan §5.2).
    pub symlinks: Vec<String>,
    pub warnings: Vec<Warning>,
    /// How reads bypassed the page cache in this run.
    pub cache_bypass: Vec<CacheBypass>,
    /// Times of this run (a resumed job only counts the resumed part).
    pub timings: Timings,
}

/// Runs a whole job with an in-memory journal: convenient for tests and
/// one-shot use. A crash loses the journal; use [`start`] for resumable jobs.
pub fn run(spec: &JobSpec, on_event: &mut dyn FnMut(&Event)) -> Result<JobReport, JobError> {
    let mut journal = journal::Journal::in_memory()?;
    start(spec, &mut journal, &RunOptions::default(), on_event)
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
