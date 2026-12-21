//! Parameters, results and events of the daemon API.
//!
//! Every type here is part of the frozen contract (`API_VERSION`). After
//! 1.0.0 it only changes additively: new optional fields, new methods, new
//! event types, new enum values that old clients may ignore.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub use wrangle_core::journal::{CardSummary, CatalogueCopy, CatalogueHit, JobSummary};
pub use wrangle_core::naming::{CameraRule, Preset, PresetDest, VolumeDest};
pub use wrangle_core::{
    DestFile, DestStatus, DestinationResult, DestinationState, ExistingFolder, FileResult,
    JobReport, Outcome, SafeToFormat, Stage, Timings, VerifyMode, Warning,
};
pub use wrangle_hash::{Digest, HashAlgo};
pub use wrangle_io::{CacheBypass, FsType, PhysicalDevice, SyncMethod, Volume};
pub use wrangle_report::{Format as ReportFormat, Written as ReportWritten};

/// No parameters / no result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

// ---------------------------------------------------------------------------
// Handshake and daemon
// ---------------------------------------------------------------------------

/// `api.hello`: the first call on every connection.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HelloParams {
    /// Who is calling, e.g. `wrangle-cli 0.2.0` or `Wrangle.app 1.0`.
    pub client: String,
    /// The API version the client was built against. The daemon refuses a
    /// different major version.
    pub api_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Hello {
    pub api_version: String,
    /// The daemon's Wrangle version.
    pub daemon_version: String,
    pub pid: u32,
    /// Journal, presets and the reports library live here.
    pub data_dir: PathBuf,
}

/// `daemon.status`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatus {
    pub api_version: String,
    pub daemon_version: String,
    pub pid: u32,
    pub data_dir: PathBuf,
    /// Unix seconds.
    pub started_unix: i64,
    /// Jobs and verify tasks currently running.
    pub active_jobs: Vec<String>,
    pub active_verify_tasks: Vec<String>,
    /// Connected clients, this one included.
    pub clients: u32,
    /// The highest event sequence number so far.
    pub last_seq: u64,
}

/// `daemon.shutdown`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ShutdownParams {
    /// Shut down even while jobs run: they are paused first and stay
    /// resumable. Without it, a busy daemon refuses (`BUSY`).
    #[serde(default)]
    pub force: bool,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// Every `job.*`, `file.*`, `destination.*`, `preflight.*` and `card.*`
    /// event.
    Jobs,
    /// `volume.mounted` / `volume.unmounted`.
    Volumes,
    /// `verify.*`.
    Verify,
}

/// `subscribe`: events then arrive as `event` notifications on this
/// connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeParams {
    /// Empty: every topic.
    #[serde(default)]
    pub topics: Vec<Topic>,
    /// Only events of this job (job topics) or verify task.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Replay the buffered events after this sequence number first
    /// (reconnect). See `Subscribed::missed`.
    #[serde(default)]
    pub since_seq: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Subscribed {
    /// The sequence number of the last event before this subscription
    /// (replayed events included).
    pub seq: u64,
    /// Some events after `since_seq` are no longer buffered: re-fetch state
    /// with `job.get` / `job.list`.
    pub missed: bool,
}

/// Every event carries a daemon-wide, gap-free sequence number.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EventEnvelope {
    pub seq: u64,
    /// Unix seconds, with fractions.
    pub time: f64,
    pub event: Event,
}

/// Live state of a job, as the daemon knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Scanning the source and running preflight checks.
    Preparing,
    /// Copying and verifying.
    Running,
    /// A pause was requested; stopping at the next buffer boundary.
    Pausing,
    /// Stopped and resumable (`job.resume`).
    Paused,
    /// Preflight refused the job. Nothing was written.
    Refused,
    /// The run ended: see `outcome` (it may still be partial or failed).
    Finished,
    Cancelled,
    /// An internal error (journal, I/O on the data folder) ended the run.
    Error,
}

/// Why preflight refused a job (plan §5.1).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Refusal {
    /// Stable machine-readable name, e.g. `no_space`, `target_exists`.
    pub kind: String,
    /// Human-readable explanation.
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Progress {
    pub stage: Stage,
    pub done_bytes: u64,
    pub total_bytes: u64,
    /// Average over the current stage.
    pub bytes_per_sec: f64,
    /// Seconds left in the current stage, when it can be estimated.
    pub eta_secs: Option<f64>,
    /// The stage that limits throughput (read, write or hash). Not measured
    /// yet: always `null` in 1.0.
    pub limiting_stage: Option<String>,
}

/// Events, tagged by `type`. Clients must ignore types they don't know.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type")]
pub enum Event {
    /// A job changed state.
    #[serde(rename = "job.state")]
    JobState {
        job_id: String,
        state: JobState,
        /// True when this run continues an earlier one.
        #[serde(default)]
        resumed: bool,
        /// Why it paused, was refused, cancelled or failed.
        #[serde(default)]
        reason: Option<String>,
        /// Set with `state: refused`.
        #[serde(default)]
        refusal: Option<Refusal>,
    },
    /// A job entered a stage (scan, preflight, copy, verify, done).
    #[serde(rename = "job.stage")]
    JobStage { job_id: String, stage: Stage },
    /// The source was scanned.
    #[serde(rename = "job.scanned")]
    JobScanned {
        job_id: String,
        files: u64,
        bytes: u64,
        /// OS junk skipped (`.DS_Store`, …).
        ignored: u64,
    },
    /// About 10 per second while copying or verifying.
    #[serde(rename = "job.progress")]
    JobProgress { job_id: String, progress: Progress },
    /// Something failed and is retried.
    #[serde(rename = "job.retry")]
    JobRetry {
        job_id: String,
        path: String,
        /// `null`: the source.
        destination: Option<u32>,
        attempt: u32,
        reason: String,
    },
    #[serde(rename = "file.failed")]
    FileFailed {
        job_id: String,
        path: String,
        /// `null`: the source.
        destination: Option<u32>,
        reason: String,
    },
    /// A destination dropped out (unplugged, full). The others continue.
    #[serde(rename = "destination.unavailable")]
    DestinationUnavailable {
        job_id: String,
        destination: u32,
        reason: String,
    },
    #[serde(rename = "preflight.warning")]
    PreflightWarning { job_id: String, warning: Warning },
    /// The run ended with the card SAFE TO FORMAT.
    #[serde(rename = "card.safe")]
    CardSafe {
        job_id: String,
        verdict: SafeToFormat,
    },
    /// The run ended and the card is NOT safe to format; `verdict.reasons`
    /// says why.
    #[serde(rename = "card.not_safe")]
    CardNotSafe {
        job_id: String,
        verdict: SafeToFormat,
    },
    /// The run is over and its report is available (`job.get`).
    #[serde(rename = "job.finished")]
    JobFinished {
        job_id: String,
        state: JobState,
        /// `null` when the job was refused or hit an internal error.
        outcome: Option<Outcome>,
        /// The CLI's exit code for this result (0 verified, 1 error,
        /// 2 partial, 3 failed, 4 refused, 5 paused or cancelled).
        exit_code: i32,
    },
    #[serde(rename = "volume.mounted")]
    VolumeMounted { volume: Volume },
    #[serde(rename = "volume.unmounted")]
    VolumeUnmounted { volume: Volume },
    #[serde(rename = "verify.progress")]
    VerifyProgress {
        task_id: String,
        files_done: u64,
        /// The file being read now.
        current: String,
    },
    #[serde(rename = "verify.done")]
    VerifyDone {
        task_id: String,
        state: VerifyState,
        /// 0 matches, 1 error, 3 mismatch, 5 cancelled.
        exit_code: i32,
    },
}

impl Event {
    pub fn topic(&self) -> Topic {
        match self {
            Event::VolumeMounted { .. } | Event::VolumeUnmounted { .. } => Topic::Volumes,
            Event::VerifyProgress { .. } | Event::VerifyDone { .. } => Topic::Verify,
            _ => Topic::Jobs,
        }
    }

    /// The job or verify task this event belongs to.
    pub fn owner(&self) -> Option<&str> {
        match self {
            Event::JobState { job_id, .. }
            | Event::JobStage { job_id, .. }
            | Event::JobScanned { job_id, .. }
            | Event::JobProgress { job_id, .. }
            | Event::JobRetry { job_id, .. }
            | Event::FileFailed { job_id, .. }
            | Event::DestinationUnavailable { job_id, .. }
            | Event::PreflightWarning { job_id, .. }
            | Event::CardSafe { job_id, .. }
            | Event::CardNotSafe { job_id, .. }
            | Event::JobFinished { job_id, .. } => Some(job_id),
            Event::VerifyProgress { task_id, .. } | Event::VerifyDone { task_id, .. } => {
                Some(task_id)
            }
            Event::VolumeMounted { .. } | Event::VolumeUnmounted { .. } => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// A preset by name (`preset.list`) or given in full.
#[allow(clippy::large_enum_variant)] // built once per request
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PresetRef {
    Name(String),
    Inline(Preset),
}

/// `job.plan` / `job.start`: an offload, exactly as the CLI's `offload`
/// options describe it. Fields left out come from the preset, then the
/// defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct OffloadRequest {
    /// The card or folder to offload. Absolute.
    pub source: PathBuf,
    /// Copy only these files and folders (with everything in them), relative
    /// to `source`; they keep their place in the card folder. Empty:
    /// everything. The verdict of such a job is never SAFE TO FORMAT. Since
    /// 1.3: an older daemon ignores this field and copies the whole source,
    /// so check `api_version` first.
    #[serde(default)]
    pub selection: Vec<PathBuf>,
    /// Destinations, after the preset's own.
    #[serde(default)]
    pub destinations: Vec<PresetDest>,
    /// Name of the card folder on every destination, e.g. `A001` for a card
    /// that mounts as `Untitled`. Also the card's label for the preset's
    /// rules and the `{reel}` and `{card_label}` tokens. Default: the source
    /// folder's name. Since 1.1.
    #[serde(default)]
    pub card_name: Option<String>,
    #[serde(default)]
    pub preset: Option<PresetRef>,
    /// Folder template between each destination and the card, e.g.
    /// `{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}`.
    #[serde(default)]
    pub path: Option<String>,
    /// Token values; override the preset's.
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    /// Shoot day for `{date}`, `YYYY-MM-DD`. Default: today.
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub mode: Option<VerifyMode>,
    /// The first is used for verification.
    #[serde(default)]
    pub hash: Option<Vec<HashAlgo>>,
    /// Verified copies on separate drives needed for SAFE TO FORMAT.
    #[serde(default)]
    pub copies: Option<u32>,
    #[serde(default)]
    pub legacy_mhl: bool,
    #[serde(default)]
    pub existing: Option<ExistingFolder>,
    /// Initials: count drives that report no identity as separate devices.
    #[serde(default)]
    pub unknown_devices_sign_off: Option<String>,
    /// Report formats. Empty list: no reports. Default: all.
    #[serde(default)]
    pub reports: Option<Vec<ReportFormat>>,
    /// I/O buffer size in MiB (1–256). Default 8.
    #[serde(default)]
    pub chunk_mib: Option<u32>,
}

/// `job.plan`: what `job.start` would do. Nothing is written.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Plan {
    /// Canonical source path.
    pub source: PathBuf,
    /// `<dest>/<path>/<card>` per destination.
    pub roots: Vec<PathBuf>,
    pub files: u64,
    pub bytes: u64,
    pub mode: VerifyMode,
    pub algos: Vec<HashAlgo>,
    pub copies: u32,
    /// Token values used for naming.
    pub tokens: BTreeMap<String, String>,
    pub reports: Vec<ReportFormat>,
    pub warnings: Vec<Warning>,
    /// Naming warnings, e.g. a card label that doesn't match the preset's
    /// pattern.
    pub notes: Vec<String>,
    /// Set when preflight would refuse the job.
    pub refusal: Option<Refusal>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Started {
    pub job_id: String,
    /// Naming warnings (as in `Plan::notes`).
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobRef {
    pub job_id: String,
}

/// Parameters of `job.resume` (API 1.2): a job id, plus where the card or
/// drives are mounted now when they moved since the job ran.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ResumeParams {
    pub job_id: String,
    /// The card's mount path now, when it came back at another path
    /// (`/Volumes/NO NAME 1`). It must still be the same card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Destination drives that are mounted at another path now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved_destinations: Vec<MovedDestination>,
}

/// A destination drive at a new path.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MovedDestination {
    /// Index of the destination in the job, from 0 (as in events).
    pub destination: u32,
    /// The folder that holds the card folder now (as given to `offload -d`).
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListParams {
    /// Default 20.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One job in `job.list`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobInfo {
    pub job_id: String,
    pub source: String,
    pub state: JobState,
    pub reason: Option<String>,
    /// Unix seconds.
    pub created_unix: i64,
    /// The latest run's outcome, once one finished.
    pub outcome: Option<Outcome>,
    /// While running.
    pub progress: Option<Progress>,
}

/// `job.get`: everything the daemon knows about a job.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobDetail {
    pub job_id: String,
    pub source: String,
    pub state: JobState,
    pub reason: Option<String>,
    pub created_unix: i64,
    /// While running.
    pub progress: Option<Progress>,
    /// Set when preflight refused the job.
    pub refusal: Option<Refusal>,
    /// The report of the latest finished run.
    pub report: Option<JobReport>,
    /// Report files written at the end of the latest run in this daemon.
    pub reports_written: Vec<ReportWritten>,
    /// Naming warnings from the request.
    pub notes: Vec<String>,
    /// As in `job.finished`, once the run is over.
    pub exit_code: Option<i32>,
}

// ---------------------------------------------------------------------------
// Cards, volumes, presets, catalogue
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct CardListParams {
    /// Only cards offloaded since then (Unix seconds). Default: the last
    /// 24 hours.
    #[serde(default)]
    pub since_unix: Option<i64>,
    /// Default 100.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CardRef {
    pub fingerprint: String,
}

/// One preset in `preset.list`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PresetInfo {
    /// File name without `.toml`; what `preset.get` takes.
    pub name: String,
    /// The preset's own display name.
    pub display_name: Option<String>,
    pub color: Option<String>,
    /// Set when the file cannot be parsed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PresetName {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PresetSave {
    /// Letters, digits, `-`, `_` and spaces.
    pub name: String,
    pub preset: Preset,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Substring, or a pattern with `*` and `?`.
    pub query: String,
    /// Default 50.
    #[serde(default)]
    pub limit: Option<u32>,
}

// ---------------------------------------------------------------------------
// Verify a folder against its MHL history
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VerifyParams {
    /// The folder that contains `ascmhl/`. Absolute.
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VerifyStarted {
    pub task_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VerifyRef {
    pub task_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerifyState {
    Running,
    /// Every file matches the history.
    Ok,
    /// Something is missing, new, different or unreadable.
    Mismatch,
    /// The history could not be read at all.
    Error,
    /// Stopped by `verify.cancel`: no verdict. Since 1.1.
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VerifyTask {
    pub task_id: String,
    pub path: PathBuf,
    pub state: VerifyState,
    pub files_done: u64,
    /// Why there is no result: the history could not be read, or the task
    /// was stopped.
    pub error: Option<String>,
    pub result: Option<VerifyResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SizeMismatch {
    pub path: String,
    pub expected: u64,
    pub actual: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HashMismatch {
    pub path: String,
    pub format: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadError {
    pub path: String,
    pub error: String,
}

/// The outcome of a folder verification (paths relative to the folder).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VerifyResult {
    pub ok: bool,
    pub verified: u64,
    pub missing: Vec<String>,
    pub new_files: Vec<String>,
    pub size_mismatches: Vec<SizeMismatch>,
    pub hash_mismatches: Vec<HashMismatch>,
    pub unverifiable: Vec<String>,
    pub read_errors: Vec<ReadError>,
    pub chain_issues: Vec<String>,
    pub reference_issues: Vec<String>,
    /// The full human-readable report.
    pub report: String,
}
