//! The crash-safe job journal (plan §3.6).
//!
//! SQLite in WAL mode with `synchronous=FULL`. Every state change is
//! committed before the engine takes the next step, so after a crash, power
//! cut or yanked cable the journal never claims more than really happened:
//!
//! ```text
//! per file, per destination:  pending → writing → written → verified
//!                                                         ↘ failed
//! ```
//!
//! `written` means: fully written, flushed and renamed to its final name.

use crate::VerifyMode;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wrangle_hash::{Digest, HashAlgo};
use wrangle_io::SyncMethod;

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

const SCHEMA_VERSION: i32 = 5;

/// Upgrades a version-1 journal (Phase 1 development builds).
const MIGRATE_1_TO_2: &str = r#"
ALTER TABLE jobs ADD COLUMN options_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE destinations ADD COLUMN mhl TEXT;
ALTER TABLE files ADD COLUMN other_hashes TEXT;
"#;

/// Version 3: the physical devices behind each destination (catalogue).
const MIGRATE_2_TO_3: &str = r#"
ALTER TABLE destinations ADD COLUMN devices_json TEXT;
CREATE INDEX IF NOT EXISTS jobs_fingerprint ON jobs(fingerprint);
"#;

const MIGRATE_3_TO_4: &str = r#"
ALTER TABLE file_dest ADD COLUMN preexisting INTEGER NOT NULL DEFAULT 0;
"#;

/// Version 5: the report of each job's last run (the daemon serves it).
const MIGRATE_4_TO_5: &str = r#"
ALTER TABLE jobs ADD COLUMN report_json TEXT;
"#;

const SCHEMA: &str = r#"
CREATE TABLE jobs (
    id            TEXT PRIMARY KEY,
    created_unix  INTEGER NOT NULL,
    source        BLOB NOT NULL,
    source_display TEXT NOT NULL,
    mode          TEXT NOT NULL,
    algo          TEXT NOT NULL,
    chunk_size    INTEGER NOT NULL,
    buffers       INTEGER NOT NULL,
    ignore_json   TEXT NOT NULL,
    fingerprint   TEXT NOT NULL,
    phase         TEXT NOT NULL,
    reason        TEXT,
    options_json  TEXT NOT NULL DEFAULT '{}',
    report_json   TEXT
);
CREATE TABLE destinations (
    job_id      TEXT NOT NULL REFERENCES jobs(id),
    idx         INTEGER NOT NULL,
    parent      BLOB NOT NULL,
    root        BLOB NOT NULL,
    root_display TEXT NOT NULL,
    state       TEXT NOT NULL,
    reason      TEXT,
    sync_method TEXT,
    mhl         TEXT,
    devices_json TEXT,
    PRIMARY KEY (job_id, idx)
);
CREATE TABLE files (
    job_id        TEXT NOT NULL REFERENCES jobs(id),
    idx           INTEGER NOT NULL,
    rel           BLOB NOT NULL,
    rel_display   TEXT NOT NULL,
    size          INTEGER NOT NULL,
    mtime_secs    INTEGER NOT NULL,
    mtime_nanos   INTEGER NOT NULL,
    source_hash   TEXT,
    source_verify_hash TEXT,
    source_error  TEXT,
    other_hashes  TEXT,
    PRIMARY KEY (job_id, idx)
);
CREATE TABLE file_dest (
    job_id    TEXT NOT NULL,
    file_idx  INTEGER NOT NULL,
    dest_idx  INTEGER NOT NULL,
    state     TEXT NOT NULL,
    hash      TEXT,
    error     TEXT,
    attempts  INTEGER NOT NULL DEFAULT 0,
    preexisting INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, file_idx, dest_idx)
);
CREATE TABLE events (
    job_id  TEXT NOT NULL,
    ts_unix REAL NOT NULL,
    kind    TEXT NOT NULL,
    detail  TEXT NOT NULL
);
CREATE INDEX events_job ON events(job_id);
CREATE INDEX files_rel ON files(rel_display);
CREATE INDEX jobs_fingerprint ON jobs(fingerprint);
"#;

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPhase {
    Running,
    /// Stopped on request or because the source vanished; resumable.
    Paused,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestState {
    Active,
    /// Unplugged or unreachable. Resumable.
    Lost,
    /// Ran out of space. Resumable once space is freed.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdState {
    Pending,
    Writing,
    Written,
    Verified,
    Failed,
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: String,
    pub created: SystemTime,
    pub source: PathBuf,
    pub mode: VerifyMode,
    /// Hash algorithms computed from the copy stream; the first one is
    /// used for verification.
    pub algos: Vec<HashAlgo>,
    pub chunk_size: usize,
    pub buffers: usize,
    pub ignore: Vec<String>,
    pub fingerprint: String,
    pub phase: JobPhase,
    pub reason: Option<String>,
    pub options: JobOptions,
}

impl JobRow {
    /// The verification algorithm.
    pub fn algo(&self) -> HashAlgo {
        self.algos[0]
    }
}

/// Job settings that don't need their own column.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct JobOptions {
    /// Verified copies on distinct physical devices needed for SAFE TO FORMAT.
    #[serde(default)]
    pub min_copies: usize,
    /// Also write a legacy MHL 1.1 file on each destination.
    #[serde(default)]
    pub legacy_mhl: bool,
    /// Folders between each destination and the card folder (from tokens).
    #[serde(default)]
    pub subfolder: PathBuf,
    /// Token values (production, camera, reel, …) for reports.
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, String>,
    /// Who signed off on counting drives of unknown identity as separate
    /// physical devices for SAFE TO FORMAT (initials). `None`: not signed.
    #[serde(default)]
    pub unknown_devices_sign_off: Option<String>,
    /// The card folder's name, when not taken from the source.
    #[serde(default)]
    pub card_name: Option<String>,
    /// Report formats written when the job ends (see `JobSpec`).
    #[serde(default)]
    pub report_formats: Option<Vec<String>>,
    /// Only these parts of the source are copied (see `JobSpec`).
    #[serde(default)]
    pub selection: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DestRow {
    pub parent: PathBuf,
    pub root: PathBuf,
    pub state: DestState,
    pub reason: Option<String>,
    pub sync_method: Option<SyncMethod>,
    /// MHL files written for this destination, relative to its root.
    pub mhl: Vec<String>,
    /// The physical devices behind it when the job ran (catalogue: which
    /// drive holds a clip, even when it is offline).
    pub devices: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FileDest {
    pub state: FdState,
    pub hash: Option<Digest>,
    pub error: Option<String>,
    /// Completed write attempts (a mismatch on readback triggers one re-copy).
    pub attempts: u32,
    /// The file was already at the destination when the job started (merge
    /// into an existing folder). Never written or deleted by Wrangle; it
    /// only counts as verified after an uncached re-hash matches the source.
    pub preexisting: bool,
}

#[derive(Debug, Clone)]
pub struct FileRow {
    pub rel: PathBuf,
    pub size: u64,
    pub mtime: SystemTime,
    pub source_hash: Option<Digest>,
    pub source_verify_hash: Option<Digest>,
    pub source_error: Option<String>,
    /// Hashes in the job's other algorithms, from the same copy stream.
    pub other_hashes: Vec<Digest>,
    pub dests: Vec<FileDest>,
}

/// One file found by [`Journal::find`], with every copy of it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct CatalogueHit {
    pub job_id: String,
    #[serde(skip)]
    pub file_idx: usize,
    /// Relative to the card / source folder.
    pub path: String,
    pub size: u64,
    /// `algo:hex` for every algorithm of the job.
    pub hashes: Vec<String>,
    pub job_created_unix: i64,
    pub source: String,
    pub job_phase: String,
    pub copies: Vec<CatalogueCopy>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct CatalogueCopy {
    /// The card folder on that destination.
    pub root: String,
    /// Physical devices it was on (serials where known).
    pub devices: Vec<String>,
    /// active, lost or full (when the job last ran).
    pub destination_state: String,
    /// pending, writing, written, verified or failed.
    pub state: String,
}

/// One line of `wrangle status`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct JobSummary {
    pub id: String,
    pub source: String,
    /// running, paused, completed or cancelled.
    pub phase: String,
    pub reason: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    pub created_unix: i64,
}

/// A card (by content fingerprint) and its most recent job: the card wall.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct CardSummary {
    /// Sorted paths, sizes and mtimes of the card's files, hashed.
    pub fingerprint: String,
    /// Source path of the most recent job.
    pub source: String,
    /// The most recent job of this card.
    pub job_id: String,
    pub phase: String,
    pub created_unix: i64,
    /// Every job of this card, most recent first.
    pub jobs: Vec<String>,
    /// The verdict of the most recent run, when it reached the end.
    pub safe_to_format: Option<crate::SafeToFormat>,
}

/// The whole persisted state of a job, loaded into memory.
#[derive(Debug, Clone)]
pub struct JobData {
    pub job: JobRow,
    pub dests: Vec<DestRow>,
    pub files: Vec<FileRow>,
}

impl JobData {
    /// Why this job can't be resumed, if it can't: it was cancelled, or it
    /// already ended with every file verified on every destination. A
    /// finished job is never re-run: that would repeat its verdict for a card
    /// that may have been reused since.
    pub fn why_not_resumable(&self) -> Option<String> {
        match self.job.phase {
            JobPhase::Cancelled => Some("the job was cancelled".into()),
            JobPhase::Completed
                if self.dests.iter().all(|d| d.state == DestState::Active)
                    && self.files.iter().all(|f| {
                        f.source_error.is_none()
                            && f.dests.iter().all(|x| x.state == FdState::Verified)
                    }) =>
            {
                Some(
                    "the job already finished with every copy verified; to check the \
                     copies again, run `wrangle verify <card folder>` on each destination"
                        .into(),
                )
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------------

macro_rules! str_enum {
    ($t:ty { $($v:ident => $s:literal),* $(,)? }) => {
        impl $t {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$v => $s),* }
            }
        }
        impl FromStr for $t {
            type Err = String;
            fn from_str(s: &str) -> std::result::Result<Self, String> {
                match s { $($s => Ok(Self::$v),)* _ => Err(format!("bad {}: {s}", stringify!($t))) }
            }
        }
    };
}

str_enum!(JobPhase { Running => "running", Paused => "paused", Completed => "completed", Cancelled => "cancelled" });
str_enum!(DestState { Active => "active", Lost => "lost", Full => "full" });
str_enum!(FdState { Pending => "pending", Writing => "writing", Written => "written", Verified => "verified", Failed => "failed" });

fn sync_str(m: SyncMethod) -> &'static str {
    match m {
        SyncMethod::FullFsync => "full_fsync",
        SyncMethod::Fsync => "fsync",
        SyncMethod::FlushFileBuffers => "flush_file_buffers",
    }
}

fn parse_sync(s: &str) -> Option<SyncMethod> {
    Some(match s {
        "full_fsync" => SyncMethod::FullFsync,
        "fsync" => SyncMethod::Fsync,
        "flush_file_buffers" => SyncMethod::FlushFileBuffers,
        _ => return None,
    })
}

fn conv_err(e: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.to_string().into())
}

fn parse<T: FromStr>(s: String) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    s.parse::<T>().map_err(conv_err)
}

fn algos_to_str(algos: &[HashAlgo]) -> String {
    algos.iter().map(|a| a.name()).collect::<Vec<_>>().join(",")
}

/// `xxh64` (version 1) or `xxh64,md5`.
fn algos_from_str(s: &str) -> Result<Vec<HashAlgo>> {
    let v = s
        .split(',')
        .map(|a| HashAlgo::from_str(a.trim()).map_err(conv_err))
        .collect::<Result<Vec<_>>>()?;
    if v.is_empty() {
        return Err(conv_err("job without hash algorithm"));
    }
    Ok(v)
}

/// `algo:hex` (raw digest bytes, also for C4).
pub(crate) fn digest_to_str(d: &Digest) -> String {
    format!("{}:{}", d.algo.name(), d.hex())
}

pub(crate) fn digest_from_str(s: &str) -> Result<Digest> {
    let (algo, hex) = s
        .split_once(':')
        .ok_or_else(|| conv_err("digest without algo"))?;
    let algo = HashAlgo::from_str(algo).map_err(conv_err)?;
    if hex.len() % 2 != 0 {
        return Err(conv_err("odd hex"));
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<std::result::Result<Vec<u8>, _>>()
        .map_err(conv_err)?;
    Ok(Digest { algo, bytes })
}

fn opt_digest(s: Option<String>) -> Result<Option<Digest>> {
    s.map(|s| digest_from_str(&s)).transpose()
}

/// Paths are stored as their exact OS bytes (plan §5.1: store original bytes).
#[cfg(unix)]
pub(crate) fn path_to_bytes(p: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    p.as_os_str().as_bytes().to_vec()
}

#[cfg(unix)]
pub(crate) fn path_from_bytes(b: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(b))
}

#[cfg(windows)]
pub(crate) fn path_to_bytes(p: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str()
        .encode_wide()
        .flat_map(|u| u.to_le_bytes())
        .collect()
}

#[cfg(windows)]
pub(crate) fn path_from_bytes(b: &[u8]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let wide: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    PathBuf::from(std::ffi::OsString::from_wide(&wide))
}

fn time_to_parts(t: SystemTime) -> (i64, i64) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => {
            let d = e.duration();
            // Before 1970: floor to the second below, keep nanos positive.
            let (s, n) = (d.as_secs() as i64, d.subsec_nanos() as i64);
            if n == 0 {
                (-s, 0)
            } else {
                (-s - 1, 1_000_000_000 - n)
            }
        }
    }
}

fn time_from_parts(secs: i64, nanos: i64) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, nanos as u32)
    } else {
        UNIX_EPOCH - Duration::from_secs((-secs) as u64) + Duration::from_nanos(nanos as u64)
    }
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// A short, sortable, unique-enough job id: `YYYYMMDD-HHMMSS-xxxx` (UTC).
pub fn new_job_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix(secs as i64);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    hasher.write_u32(std::process::id());
    format!(
        "{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{:04x}",
        hasher.finish() & 0xffff
    )
}

/// UTC civil time from a Unix timestamp (Howard Hinnant's algorithm).
pub(crate) fn civil_from_unix(t: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (
        y,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
    )
}

/// Where the journal lives: `$WRANGLE_HOME/wrangle.db`, else the platform's
/// per-user data folder.
/// Wrangle's per-user data folder (journal, report library).
pub fn data_dir() -> PathBuf {
    default_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub fn default_path() -> PathBuf {
    if let Some(h) = std::env::var_os("WRANGLE_HOME") {
        return PathBuf::from(h).join("wrangle.db");
    }
    let base = if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support/Wrangle"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Wrangle"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(|x| PathBuf::from(x).join("wrangle"))
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/wrangle"))
            })
    };
    base.unwrap_or_else(|| PathBuf::from(".wrangle"))
        .join("wrangle.db")
}

// ---------------------------------------------------------------------------
// Journal
// ---------------------------------------------------------------------------

pub struct Journal {
    conn: Connection,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::metadata(path) {
            // SQLite would take an empty file for a new journal and the job
            // history would be gone without a word.
            Ok(m) if m.len() == 0 => {
                return Err(conv_err(format!(
                    "the journal {} is empty (0 bytes): it was truncated or replaced. \
                     Restore it from a backup, or move it away to start a new one",
                    path.display()
                )))
            }
            Ok(_) => {}
            Err(_) => {
                // New journal: user-only, it lists every card and path.
                let mut o = std::fs::OpenOptions::new();
                o.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
                let _ = o.open(path);
                let conn = Connection::open(path)?;
                return Self::init(conn);
            }
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// An in-memory journal (tests, `--no-journal` runs).
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        // On macOS, also issue F_FULLFSYNC for the journal itself.
        conn.pragma_update(None, "fullfsync", "ON")?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let v: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if v == 0 {
            conn.execute_batch(SCHEMA)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else if v < SCHEMA_VERSION {
            if v < 2 {
                conn.execute_batch(MIGRATE_1_TO_2)?;
            }
            if v < 3 {
                conn.execute_batch(MIGRATE_2_TO_3)?;
            }
            if v < 4 {
                conn.execute_batch(MIGRATE_3_TO_4)?;
            }
            conn.execute_batch(MIGRATE_4_TO_5)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else if v != SCHEMA_VERSION {
            return Err(conv_err(format!(
                "journal schema version {v} is newer than this Wrangle ({SCHEMA_VERSION})"
            )));
        }
        Ok(Journal { conn })
    }

    pub fn create_job(&mut self, data: &JobData) -> Result<()> {
        let tx = self.conn.transaction()?;
        let j = &data.job;
        let created = j
            .created
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0) as i64;
        tx.execute(
            "INSERT INTO jobs (id, created_unix, source, source_display, mode, algo, chunk_size, \
             buffers, ignore_json, fingerprint, phase, reason, options_json) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                j.id,
                created,
                path_to_bytes(&j.source),
                j.source.to_string_lossy(),
                j.mode.as_str(),
                algos_to_str(&j.algos),
                j.chunk_size as i64,
                j.buffers as i64,
                serde_json::to_string(&j.ignore).expect("strings serialise"),
                j.fingerprint,
                j.phase.as_str(),
                j.reason,
                serde_json::to_string(&j.options).expect("options serialise"),
            ],
        )?;
        for (i, d) in data.dests.iter().enumerate() {
            tx.execute(
                "INSERT INTO destinations (job_id, idx, parent, root, root_display, state, reason, \
                 sync_method, devices_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    j.id,
                    i as i64,
                    path_to_bytes(&d.parent),
                    path_to_bytes(&d.root),
                    d.root.to_string_lossy(),
                    d.state.as_str(),
                    d.reason,
                    d.sync_method.map(sync_str),
                    serde_json::to_string(&d.devices).expect("strings serialise"),
                ],
            )?;
        }
        {
            let mut fstmt = tx.prepare(
                "INSERT INTO files (job_id, idx, rel, rel_display, size, mtime_secs, mtime_nanos) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )?;
            let mut dstmt = tx.prepare(
                "INSERT INTO file_dest (job_id, file_idx, dest_idx, state, attempts, preexisting) \
                 VALUES (?1,?2,?3,?4,0,?5)",
            )?;
            for (i, f) in data.files.iter().enumerate() {
                let (s, n) = time_to_parts(f.mtime);
                fstmt.execute(params![
                    j.id,
                    i as i64,
                    path_to_bytes(&f.rel),
                    f.rel.to_string_lossy(),
                    f.size as i64,
                    s,
                    n
                ])?;
                for (d, fd) in f.dests.iter().enumerate() {
                    dstmt.execute(params![
                        j.id,
                        i as i64,
                        d as i64,
                        fd.state.as_str(),
                        fd.preexisting
                    ])?;
                }
            }
        }
        tx.commit()
    }

    pub fn load(&self, id: &str) -> Result<Option<JobData>> {
        let job = self
            .conn
            .query_row(
                "SELECT id, created_unix, source, mode, algo, chunk_size, buffers, ignore_json, \
                 fingerprint, phase, reason, options_json FROM jobs WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, String>(11)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, created, source, mode, algo, chunk, bufs, ignore, fp, phase, reason, opts)) =
            job
        else {
            return Ok(None);
        };
        let job = JobRow {
            id: id.clone(),
            created: UNIX_EPOCH + Duration::from_secs(created.max(0) as u64),
            source: path_from_bytes(&source),
            mode: parse(mode)?,
            algos: algos_from_str(&algo)?,
            chunk_size: chunk as usize,
            buffers: bufs as usize,
            ignore: serde_json::from_str(&ignore).map_err(conv_err)?,
            fingerprint: fp,
            phase: parse(phase)?,
            reason,
            options: serde_json::from_str(&opts).map_err(conv_err)?,
        };

        let mut stmt = self.conn.prepare(
            "SELECT parent, root, state, reason, sync_method, mhl, devices_json FROM destinations WHERE job_id = ?1 ORDER BY idx",
        )?;
        let dests = stmt
            .query_map(params![id], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?
            .map(|row| {
                let (p, root, st, reason, sm, mhl, devs) = row?;
                Ok(DestRow {
                    parent: path_from_bytes(&p),
                    root: path_from_bytes(&root),
                    state: parse(st)?,
                    reason,
                    sync_method: sm.as_deref().and_then(parse_sync),
                    mhl: mhl
                        .map(|m| serde_json::from_str(&m).map_err(conv_err))
                        .transpose()?
                        .unwrap_or_default(),
                    devices: devs
                        .map(|m| serde_json::from_str(&m).map_err(conv_err))
                        .transpose()?
                        .unwrap_or_default(),
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let mut stmt = self.conn.prepare(
            "SELECT rel, size, mtime_secs, mtime_nanos, source_hash, source_verify_hash, source_error, \
             other_hashes FROM files WHERE job_id = ?1 ORDER BY idx",
        )?;
        let mut files = stmt
            .query_map(params![id], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?
            .map(|row| {
                let (rel, size, s, n, sh, svh, se, oh) = row?;
                Ok(FileRow {
                    rel: path_from_bytes(&rel),
                    size: size as u64,
                    mtime: time_from_parts(s, n),
                    source_hash: opt_digest(sh)?,
                    source_verify_hash: opt_digest(svh)?,
                    source_error: se,
                    other_hashes: oh
                        .as_deref()
                        .unwrap_or("")
                        .split_whitespace()
                        .map(digest_from_str)
                        .collect::<Result<_>>()?,
                    dests: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let mut stmt = self.conn.prepare(
            "SELECT file_idx, dest_idx, state, hash, error, attempts, preexisting FROM file_dest \
             WHERE job_id = ?1 ORDER BY file_idx, dest_idx",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, bool>(6)?,
            ))
        })?;
        for row in rows {
            let (fi, di, st, h, e, a, pre) = row?;
            let f = files
                .get_mut(fi as usize)
                .ok_or_else(|| conv_err("file index"))?;
            if f.dests.len() != di as usize {
                return Err(conv_err("destination index gap"));
            }
            f.dests.push(FileDest {
                state: parse(st)?,
                hash: opt_digest(h)?,
                error: e,
                attempts: a as u32,
                preexisting: pre,
            });
        }
        Ok(Some(JobData { job, dests, files }))
    }

    pub fn set_phase(&mut self, id: &str, phase: JobPhase, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET phase = ?2, reason = ?3 WHERE id = ?1",
            params![id, phase.as_str(), reason],
        )?;
        Ok(())
    }

    /// Records that the card of a job is now mounted at another path.
    pub fn set_source(&mut self, id: &str, source: &Path) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET source = ?2, source_display = ?3 WHERE id = ?1",
            params![id, path_to_bytes(source), source.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Stores a job's options again (after a change on resume).
    pub fn set_options(&mut self, id: &str, o: &JobOptions) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET options_json = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(o).expect("options serialise")],
        )?;
        Ok(())
    }

    /// Records that a destination drive is now mounted at another path.
    pub fn move_dest(&mut self, id: &str, d: usize, parent: &Path, root: &Path) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET parent = ?3, root = ?4, root_display = ?5 \
             WHERE job_id = ?1 AND idx = ?2",
            params![
                id,
                d as i64,
                path_to_bytes(parent),
                path_to_bytes(root),
                root.to_string_lossy()
            ],
        )?;
        Ok(())
    }

    pub fn set_dest(&mut self, id: &str, d: usize, row: &DestRow) -> Result<()> {
        self.conn.execute(
            "UPDATE destinations SET state = ?3, reason = ?4, sync_method = ?5, mhl = ?6, \
             devices_json = ?7 WHERE job_id = ?1 AND idx = ?2",
            params![
                id,
                d as i64,
                row.state.as_str(),
                row.reason,
                row.sync_method.map(sync_str),
                serde_json::to_string(&row.mhl).expect("strings serialise"),
                serde_json::to_string(&row.devices).expect("strings serialise"),
            ],
        )?;
        Ok(())
    }

    /// Persists a file's source fields and the given destination states in
    /// one transaction.
    pub fn save_file(&mut self, id: &str, idx: usize, f: &FileRow, dests: &[usize]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE files SET source_hash = ?3, source_verify_hash = ?4, source_error = ?5, \
             other_hashes = ?6 WHERE job_id = ?1 AND idx = ?2",
            params![
                id,
                idx as i64,
                f.source_hash.as_ref().map(digest_to_str),
                f.source_verify_hash.as_ref().map(digest_to_str),
                f.source_error,
                f.other_hashes
                    .iter()
                    .map(digest_to_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ],
        )?;
        for &d in dests {
            let fd = &f.dests[d];
            tx.execute(
                "UPDATE file_dest SET state = ?4, hash = ?5, error = ?6, attempts = ?7, \
                 preexisting = ?8 WHERE job_id = ?1 AND file_idx = ?2 AND dest_idx = ?3",
                params![
                    id,
                    idx as i64,
                    d as i64,
                    fd.state.as_str(),
                    fd.hash.as_ref().map(digest_to_str),
                    fd.error,
                    fd.attempts as i64,
                    fd.preexisting
                ],
            )?;
        }
        tx.commit()
    }

    pub fn log(&mut self, id: &str, kind: &str, detail: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events (job_id, ts_unix, kind, detail) VALUES (?1, ?2, ?3, ?4)",
            params![id, now_unix(), kind, detail],
        )?;
        Ok(())
    }

    /// Completed jobs of a card with this fingerprint (same contents),
    /// most recent first: "this card was already offloaded".
    pub fn completed_jobs_with_fingerprint(&self, fingerprint: &str) -> Result<Vec<JobSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source_display, phase, reason, created_unix FROM jobs \
             WHERE fingerprint = ?1 AND phase = 'completed' ORDER BY created_unix DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![fingerprint], |r| {
            Ok(JobSummary {
                id: r.get(0)?,
                source: r.get(1)?,
                phase: r.get(2)?,
                reason: r.get(3)?,
                created_unix: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Catalogue search (plan §1.3, §5.5): every copy of every file whose
    /// path matches `query`, across all jobs ever run. `query` is a
    /// case-insensitive substring, or a pattern with `*` and `?` for the
    /// whole path or, without a `/`, for the file name.
    pub fn find(&self, query: &str, limit: usize) -> Result<Vec<CatalogueHit>> {
        let mut pat = String::new();
        let glob = query.contains(['*', '?']);
        if !glob {
            pat.push('%');
        }
        for c in query.chars() {
            match c {
                '%' | '_' | '\\' => {
                    pat.push('\\');
                    pat.push(c);
                }
                '*' => pat.push('%'),
                '?' => pat.push('_'),
                // Paths are stored with the system's separator: on Windows a
                // `/` in the query (`CLIPS/A001*`) means `\`.
                '/' if cfg!(windows) => pat.push_str("\\\\"),
                c => pat.push(c),
            }
        }
        if !glob {
            pat.push('%');
        }
        let mut stmt = self.conn.prepare(
            "SELECT f.job_id, f.idx, f.rel_display, f.size, f.source_hash, f.other_hashes, \
                    j.created_unix, j.source_display, j.phase, \
                    d.idx, d.root_display, d.devices_json, d.state, fd.state, fd.hash \
             FROM files f \
             JOIN jobs j ON j.id = f.job_id \
             JOIN file_dest fd ON fd.job_id = f.job_id AND fd.file_idx = f.idx \
             JOIN destinations d ON d.job_id = f.job_id AND d.idx = fd.dest_idx \
             WHERE (f.rel_display LIKE ?1 ESCAPE '\\' OR f.rel_display LIKE ?2 ESCAPE '\\') \
             ORDER BY j.created_unix DESC, f.job_id, f.idx, d.idx",
        )?;
        // A pattern without a folder (`IMG_000?.CR3`) matches the file name
        // in any folder too, not only a file at the card's top level.
        let has_folder = query.contains('/') || (cfg!(windows) && query.contains('\\'));
        let in_any_folder = if glob && !has_folder {
            // Paths are stored with the system's separator; `\` is the
            // LIKE escape character, so it is written twice.
            let sep = if cfg!(windows) { "\\\\" } else { "/" };
            format!("%{sep}{pat}")
        } else {
            pat.clone()
        };
        let rows = stmt.query_map(params![pat, in_any_folder], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, String>(12)?,
                r.get::<_, String>(13)?,
            ))
        })?;
        let mut hits: Vec<CatalogueHit> = Vec::new();
        for row in rows {
            let (job, idx, rel, size, sh, oh, created, source, phase, root, devs, dstate, state) =
                row?;
            let copy = CatalogueCopy {
                root,
                devices: devs
                    .and_then(|d| serde_json::from_str(&d).ok())
                    .unwrap_or_default(),
                destination_state: dstate,
                state,
            };
            match hits.last_mut() {
                Some(h) if h.job_id == job && h.file_idx == idx as usize => h.copies.push(copy),
                _ => {
                    if hits.len() == limit {
                        break;
                    }
                    let mut hashes: Vec<String> = sh.into_iter().collect();
                    hashes.extend(
                        oh.unwrap_or_default()
                            .split_whitespace()
                            .map(str::to_string),
                    );
                    hits.push(CatalogueHit {
                        job_id: job,
                        file_idx: idx as usize,
                        path: rel,
                        size: size as u64,
                        hashes,
                        job_created_unix: created,
                        source,
                        job_phase: phase,
                        copies: vec![copy],
                    })
                }
            }
        }
        Ok(hits)
    }

    /// Stores the report of a job's latest run.
    pub fn save_report(&mut self, r: &crate::JobReport) -> Result<()> {
        let json = serde_json::to_string(r).map_err(|e| conv_err(e.to_string()))?;
        self.conn.execute(
            "UPDATE jobs SET report_json = ?2 WHERE id = ?1",
            params![r.job_id, json],
        )?;
        Ok(())
    }

    /// The report of a job's latest run. `Ok(None)`: no such job, or it
    /// never finished a run (or ran before journal version 5).
    pub fn report(&self, id: &str) -> Result<Option<crate::JobReport>> {
        let json: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT report_json FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        match json.flatten() {
            Some(j) => serde_json::from_str(&j)
                .map(Some)
                .map_err(|e| conv_err(format!("stored report of {id}: {e}"))),
            None => Ok(None),
        }
    }

    /// Stored reports of jobs created since `since_unix`, with their options.
    pub fn reports_since(&self, since_unix: i64) -> Result<Vec<(crate::JobReport, JobOptions)>> {
        let mut stmt = self.conn.prepare(
            "SELECT report_json, options_json FROM jobs \
             WHERE created_unix >= ?1 AND report_json IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![since_unix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (report, options) = row?;
            let Ok(report) = serde_json::from_str(&report) else {
                continue;
            };
            let options = options
                .and_then(|o| serde_json::from_str(&o).ok())
                .unwrap_or_default();
            out.push((report, options));
        }
        Ok(out)
    }

    /// Marks jobs left `running` (the process that ran them died) as
    /// paused, so they can be resumed. Returns their ids.
    pub fn interrupt_running(&mut self, reason: &str) -> Result<Vec<String>> {
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM jobs WHERE phase = 'running'")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<Result<_>>()?
        };
        for id in &ids {
            self.set_phase(id, JobPhase::Paused, Some(reason))?;
        }
        Ok(ids)
    }

    /// Cards seen since `since_unix`, most recently offloaded first, with
    /// the verdict of each card's latest job.
    pub fn cards(&self, since_unix: i64, limit: usize) -> Result<Vec<CardSummary>> {
        self.card_rows("created_unix >= ?1", &since_unix, limit)
    }

    /// One card by fingerprint, with all its jobs.
    pub fn card(&self, fingerprint: &str) -> Result<Option<CardSummary>> {
        Ok(self
            .card_rows("fingerprint = ?1", &fingerprint, 1)?
            .into_iter()
            .next())
    }

    fn card_rows(
        &self,
        filter: &str,
        arg: &dyn rusqlite::ToSql,
        limit: usize,
    ) -> Result<Vec<CardSummary>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT fingerprint, source_display, id, phase, created_unix, report_json FROM jobs \
             WHERE {filter} ORDER BY created_unix DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map(params![arg], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut cards: Vec<CardSummary> = Vec::new();
        let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for row in rows {
            let (fp, source, id, phase, created, report) = row?;
            if let Some(&i) = at.get(&fp) {
                cards[i].jobs.push(id);
                continue;
            }
            if cards.len() >= limit {
                continue;
            }
            at.insert(fp.clone(), cards.len());
            let safe = report
                .and_then(|j| serde_json::from_str::<crate::JobReport>(&j).ok())
                .map(|r| r.safe_to_format);
            cards.push(CardSummary {
                fingerprint: fp,
                source,
                job_id: id.clone(),
                phase,
                created_unix: created,
                jobs: vec![id],
                safe_to_format: safe,
            });
        }
        Ok(cards)
    }

    /// Most recent first.
    pub fn list_jobs(&self, limit: usize) -> Result<Vec<JobSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source_display, phase, reason, created_unix FROM jobs \
             ORDER BY created_unix DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(JobSummary {
                id: r.get(0)?,
                source: r.get(1)?,
                phase: r.get(2)?,
                reason: r.get(3)?,
                created_unix: r.get(4)?,
            })
        })?;
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_time() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil_from_unix(1_764_765_123), (2025, 12, 3, 12, 32, 3));
        assert_eq!(civil_from_unix(951_782_400), (2000, 2, 29, 0, 0, 0));
    }

    #[test]
    fn time_roundtrip() {
        for t in [
            UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
            UNIX_EPOCH - Duration::new(10, 250),
            UNIX_EPOCH - Duration::from_secs(5),
            UNIX_EPOCH,
        ] {
            let (s, n) = time_to_parts(t);
            assert_eq!(time_from_parts(s, n), t);
        }
    }

    #[test]
    fn digest_roundtrip() {
        let mut h = HashAlgo::Xxh64.hasher();
        h.update(b"abc");
        let d = h.finish();
        assert_eq!(digest_from_str(&digest_to_str(&d)).unwrap(), d);
    }
}
