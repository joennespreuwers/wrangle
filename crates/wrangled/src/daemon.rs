//! The daemon's state and every API method.

use crate::bus::Bus;
use crate::platform::Power;
use crate::request;
use crate::server::{self, params, result, Conn, Handler};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wrangle_api::endpoint::Endpoint;
use wrangle_api::{
    code, method, CardListParams, CardRef, DaemonStatus, Empty, Event, Hello, HelloParams,
    JobDetail, JobInfo, JobRef, JobState, ListParams, OffloadRequest, Plan, PresetInfo, PresetName,
    PresetSave, Progress, Refusal, ResumeParams, RpcError, SearchParams, ShutdownParams, Started,
    SubscribeParams, VerifyParams, VerifyRef, VerifyResult, VerifyStarted, VerifyState, VerifyTask,
    API_VERSION,
};
use wrangle_core::journal::{JobPhase, Journal};
use wrangle_core::naming::Preset;
use wrangle_core::{JobControl, JobError, JobReport, JobSpec, Moved, Outcome, RunOptions, Stage};
use wrangle_report::{Format, Written};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct Config {
    pub endpoint: Endpoint,
    /// Exit after this long with no jobs and no clients. `None`: never.
    pub idle_exit: Option<Duration>,
    /// How often to look for mounted/unmounted volumes. `None`: never.
    pub volume_poll: Option<Duration>,
}

impl Config {
    pub fn new(endpoint: Endpoint) -> Config {
        Config {
            endpoint,
            idle_exit: Some(Duration::from_secs(600)),
            volume_poll: Some(Duration::from_secs(2)),
        }
    }
}

/// A job this daemon runs or ran.
pub(crate) struct Live {
    id: String,
    /// Canonical source path (one active job per source).
    source: PathBuf,
    control: JobControl,
    formats: Vec<Format>,
    st: Mutex<LiveState>,
}

struct LiveState {
    state: JobState,
    reason: Option<String>,
    progress: Option<Progress>,
    refusal: Option<Refusal>,
    report: Option<JobReport>,
    written: Vec<Written>,
    notes: Vec<String>,
    exit_code: Option<i32>,
    created_unix: i64,
    stage_start: Instant,
}

fn active(s: JobState) -> bool {
    matches!(
        s,
        JobState::Preparing | JobState::Running | JobState::Pausing
    )
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_of(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn phase_state(p: &str) -> JobState {
    match p {
        "running" => JobState::Running,
        "paused" => JobState::Paused,
        "cancelled" => JobState::Cancelled,
        _ => JobState::Finished,
    }
}

fn err(code: i64, m: impl Into<String>) -> RpcError {
    RpcError::new(code, m)
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    err(code::INTERNAL_ERROR, e.to_string())
}

/// A folder verification this daemon runs or ran.
/// The report formats a job was started with (all of them for jobs from
/// before they were recorded).
fn stored_formats(o: &wrangle_core::journal::JobOptions) -> Vec<Format> {
    match &o.report_formats {
        Some(f) => f.iter().filter_map(|x| x.parse().ok()).collect(),
        None => Format::ALL.to_vec(),
    }
}

/// A daemon stopped between storing a job's report and writing its files
/// leaves the job without reports. Writes them for recent jobs whose report
/// is missing from the report library.
fn write_missing_reports(db: &Journal, cfg: &Config) {
    let lib = cfg.endpoint.reports_dir();
    let since = unix_now() - 30 * 86_400;
    let Ok(reports) = db.reports_since(since) else {
        return;
    };
    for (report, options) in reports {
        // Only jobs that recorded their formats: older ones may have had
        // reports turned off.
        if options.report_formats.is_none() {
            continue;
        }
        let formats = stored_formats(&options);
        let Some(first) = formats.first() else {
            continue;
        };
        let stem = wrangle_report::file_stem(&report);
        if lib.join(format!("{stem}.{}", first.ext())).exists() {
            continue;
        }
        eprintln!(
            "wrangled: writing the missing reports of job {}",
            report.job_id
        );
        wrangle_report::write_all(
            &report,
            &formats,
            Some(&lib),
            &wrangle_report::Meta::current(),
        );
    }
}

/// Finished jobs and verify tasks kept in memory (for `job.get`'s report
/// paths and notes, and `verify.get`); older ones are only in the journal.
const KEEP: usize = 64;

struct Verify {
    task: Mutex<VerifyTask>,
    cancel: AtomicBool,
}

pub struct Daemon {
    pub(crate) cfg: Config,
    started_unix: i64,
    pub(crate) bus: Bus,
    jobs: Mutex<HashMap<String, Arc<Live>>>,
    verifies: Mutex<HashMap<String, Arc<Verify>>>,
    clients: AtomicU32,
    stopping: AtomicBool,
    /// A forced stop: running folder verifications give up.
    stop_verifies: AtomicBool,
    last_active: Mutex<Instant>,
    /// Read/catalogue queries. Jobs use their own connections.
    db: Mutex<Journal>,
    power: Power,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    task_ids: AtomicU64,
}

impl Daemon {
    pub(crate) fn new(cfg: Config) -> std::io::Result<Daemon> {
        let mut db = Journal::open(&cfg.endpoint.journal()).map_err(std::io::Error::other)?;
        let interrupted = db
            .interrupt_running("interrupted: the Wrangle daemon stopped while it ran")
            .map_err(std::io::Error::other)?;
        for id in interrupted {
            eprintln!("wrangled: job {id} was interrupted; it can be resumed");
        }
        write_missing_reports(&db, &cfg);
        Ok(Daemon {
            cfg,
            started_unix: unix_now(),
            bus: Bus::starting_at(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as u64),
            ),
            jobs: Mutex::new(HashMap::new()),
            verifies: Mutex::new(HashMap::new()),
            clients: AtomicU32::new(0),
            stopping: AtomicBool::new(false),
            stop_verifies: AtomicBool::new(false),
            last_active: Mutex::new(Instant::now()),
            db: Mutex::new(db),
            power: Power::default(),
            workers: Mutex::new(Vec::new()),
            task_ids: AtomicU64::new(1),
        })
    }

    fn touch(&self) {
        *self.last_active.lock().expect("clock") = Instant::now();
    }

    fn active_jobs(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .jobs
            .lock()
            .expect("jobs")
            .values()
            .filter(|l| active(l.st.lock().expect("job").state))
            .map(|l| l.id.clone())
            .collect();
        v.sort();
        v
    }

    fn active_verifies(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .verifies
            .lock()
            .expect("verifies")
            .values()
            .filter_map(|v| {
                let t = v.task.lock().expect("task");
                (t.state == VerifyState::Running).then(|| t.task_id.clone())
            })
            .collect();
        v.sort();
        v
    }

    pub(crate) fn busy(&self) -> bool {
        !self.active_jobs().is_empty() || !self.active_verifies().is_empty()
    }

    fn update_power(&self) {
        self.power.set_busy(self.busy());
    }

    /// Stops accepting new work. With `force`, running jobs are paused and
    /// running verifications stopped (they only read, and can be run again).
    /// The server stops once nothing runs.
    pub(crate) fn request_stop(&self, force: bool) {
        self.stopping.store(true, Ordering::SeqCst);
        if force {
            self.stop_verifies.store(true, Ordering::SeqCst);
            for l in self.jobs.lock().expect("jobs").values() {
                let mut st = l.st.lock().expect("job");
                if active(st.state) {
                    l.control.pause();
                    st.state = JobState::Pausing;
                }
            }
        }
        self.maybe_wake();
    }

    /// Waits up to `t` for connected clients to hang up, so the reply to a
    /// `daemon.shutdown` (and any last event) reaches them before the
    /// process exits.
    pub(crate) fn let_clients_go(&self, t: Duration) {
        let until = Instant::now() + t;
        while self.clients.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn maybe_wake(&self) {
        if self.stopping() && !self.busy() {
            server::wake(&self.cfg.endpoint);
        }
    }

    pub(crate) fn join_workers(&self) {
        let handles: Vec<_> = std::mem::take(&mut *self.workers.lock().expect("workers"));
        for h in handles {
            let _ = h.join();
        }
    }

    /// Idle long enough to exit?
    pub(crate) fn idle_for(&self) -> Option<Duration> {
        if self.clients.load(Ordering::SeqCst) > 0 || self.busy() {
            return None;
        }
        Some(self.last_active.lock().expect("clock").elapsed())
    }

    // -----------------------------------------------------------------
    // Jobs
    // -----------------------------------------------------------------

    /// Forgets the oldest finished jobs and verify tasks beyond [`KEEP`]
    /// (the journal still has every job), and threads that ended. Memory
    /// stays bounded however long the daemon runs.
    fn prune(&self) {
        {
            let mut jobs = self.jobs.lock().expect("jobs");
            let mut done: Vec<(i64, String)> = jobs
                .iter()
                .filter_map(|(id, l)| {
                    let st = l.st.lock().expect("job");
                    (!active(st.state)).then(|| (st.created_unix, id.clone()))
                })
                .collect();
            if done.len() > KEEP {
                done.sort();
                for (_, id) in &done[..done.len() - KEEP] {
                    jobs.remove(id);
                }
            }
        }
        {
            let mut vs = self.verifies.lock().expect("verifies");
            let mut done: Vec<(u64, String)> = vs
                .iter()
                .filter(|(_, v)| v.task.lock().expect("task").state != VerifyState::Running)
                .map(|(id, _)| {
                    // `verify-<unix>-<counter>`: the counter orders them.
                    let n = id.rsplit('-').next().and_then(|n| n.parse().ok());
                    (n.unwrap_or(0), id.clone())
                })
                .collect();
            if done.len() > KEEP {
                done.sort();
                for (_, id) in &done[..done.len() - KEEP] {
                    vs.remove(id);
                }
            }
        }
        self.workers
            .lock()
            .expect("workers")
            .retain(|h| !h.is_finished());
    }

    fn spawn_job(self: &Arc<Self>, live: Arc<Live>, spec: Option<JobSpec>, moved: Moved) {
        self.prune();
        let d = Arc::clone(self);
        let h = std::thread::Builder::new()
            .name(format!("wrangled-job-{}", live.id))
            .spawn(move || d.run_job(live, spec, moved))
            .expect("spawn job thread");
        self.workers.lock().expect("workers").push(h);
        self.update_power();
    }

    fn run_job(self: Arc<Self>, live: Arc<Live>, spec: Option<JobSpec>, moved: Moved) {
        let res = match Journal::open(&self.cfg.endpoint.journal()) {
            Ok(mut j) => {
                let opts = RunOptions {
                    control: live.control.clone(),
                    job_id: Some(live.id.clone()),
                    ..RunOptions::default()
                };
                let mut on_event = |e: &wrangle_core::Event| self.on_core_event(&live, e);
                match &spec {
                    Some(s) => wrangle_core::start(s, &mut j, &opts, &mut on_event),
                    None => {
                        wrangle_core::resume_moved(&live.id, &mut j, &opts, &moved, &mut on_event)
                    }
                }
            }
            Err(e) => Err(JobError::Journal(e)),
        };
        self.finish_job(&live, res);
        self.touch();
        self.update_power();
        self.maybe_wake();
    }

    fn on_core_event(&self, live: &Live, e: &wrangle_core::Event) {
        use wrangle_core::Event as C;
        let id = live.id.clone();
        let ev = match e {
            C::Job { resumed, .. } => {
                let mut st = live.st.lock().expect("job");
                if st.state == JobState::Preparing {
                    st.state = JobState::Running;
                }
                Event::JobState {
                    job_id: id,
                    state: st.state,
                    resumed: *resumed,
                    reason: None,
                    refusal: None,
                }
            }
            C::Stage { stage } => {
                let mut st = live.st.lock().expect("job");
                st.stage_start = Instant::now();
                if matches!(stage, Stage::Done) {
                    st.progress = None;
                }
                Event::JobStage {
                    job_id: id,
                    stage: *stage,
                }
            }
            C::Scanned {
                files,
                bytes,
                ignored,
            } => Event::JobScanned {
                job_id: id,
                files: *files as u64,
                bytes: *bytes,
                ignored: *ignored as u64,
            },
            C::Warning { warning } => Event::PreflightWarning {
                job_id: id,
                warning: warning.clone(),
            },
            C::Progress {
                stage,
                done_bytes,
                total_bytes,
            } => {
                let mut st = live.st.lock().expect("job");
                let secs = st.stage_start.elapsed().as_secs_f64().max(0.001);
                let bps = *done_bytes as f64 / secs;
                let eta = (bps > 0.0 && total_bytes >= done_bytes)
                    .then(|| (total_bytes - done_bytes) as f64 / bps);
                let p = Progress {
                    stage: *stage,
                    done_bytes: *done_bytes,
                    total_bytes: *total_bytes,
                    bytes_per_sec: bps,
                    eta_secs: eta,
                    limiting_stage: None,
                };
                st.progress = Some(p.clone());
                Event::JobProgress {
                    job_id: id,
                    progress: p,
                }
            }
            C::FileFailed {
                path,
                destination,
                reason,
            } => Event::FileFailed {
                job_id: id,
                path: path.clone(),
                destination: destination.map(|d| d as u32),
                reason: reason.clone(),
            },
            C::Retry {
                path,
                destination,
                attempt,
                reason,
            } => Event::JobRetry {
                job_id: id,
                path: path.clone(),
                destination: destination.map(|d| d as u32),
                attempt: *attempt,
                reason: reason.clone(),
            },
            C::DestinationUnavailable {
                destination,
                reason,
            } => Event::DestinationUnavailable {
                job_id: id,
                destination: *destination as u32,
                reason: reason.clone(),
            },
            C::Paused { reason } => {
                live.st.lock().expect("job").reason = Some(reason.clone());
                return;
            }
        };
        self.bus.publish(ev);
    }

    fn finish_job(&self, live: &Live, res: Result<JobReport, JobError>) {
        let id = live.id.clone();
        let (state, outcome, exit_code, reason, refusal) = match res {
            Ok(report) => {
                let written = if live.formats.is_empty() {
                    Vec::new()
                } else {
                    wrangle_report::write_all(
                        &report,
                        &live.formats,
                        Some(&self.cfg.endpoint.reports_dir()),
                        &wrangle_report::Meta::current(),
                    )
                };
                let state = match report.outcome {
                    Outcome::Paused => JobState::Paused,
                    Outcome::Cancelled => JobState::Cancelled,
                    _ => JobState::Finished,
                };
                let verdict = report.safe_to_format.clone();
                self.bus.publish(if verdict.safe {
                    Event::CardSafe {
                        job_id: id.clone(),
                        verdict,
                    }
                } else {
                    Event::CardNotSafe {
                        job_id: id.clone(),
                        verdict,
                    }
                });
                let out = (
                    state,
                    Some(report.outcome),
                    report.outcome.exit_code(),
                    report.reason.clone(),
                    None,
                );
                let mut st = live.st.lock().expect("job");
                st.report = Some(report);
                st.written = written;
                out
            }
            Err(JobError::Preflight(e)) => (
                JobState::Refused,
                None,
                4,
                Some(e.to_string()),
                Some(Refusal {
                    kind: e.kind().to_string(),
                    message: e.to_string(),
                }),
            ),
            Err(e) => (JobState::Error, None, 1, Some(e.to_string()), None),
        };
        {
            let mut st = live.st.lock().expect("job");
            st.state = state;
            st.reason = reason.clone();
            st.refusal = refusal.clone();
            st.exit_code = Some(exit_code);
            st.progress = None;
        }
        self.bus.publish(Event::JobState {
            job_id: id.clone(),
            state,
            resumed: false,
            reason,
            refusal,
        });
        self.bus.publish(Event::JobFinished {
            job_id: id,
            state,
            outcome,
            exit_code,
        });
    }

    fn live(&self, id: &str) -> Option<Arc<Live>> {
        self.jobs.lock().expect("jobs").get(id).cloned()
    }

    /// Registers a new live job, unless its source is already in an active
    /// job. Check and insert happen under one lock, so two calls at the same
    /// moment can't both pass.
    fn admit(&self, live: &Arc<Live>) -> Result<(), RpcError> {
        let mut jobs = self.jobs.lock().expect("jobs");
        Self::free_source(&jobs, &live.source)?;
        jobs.insert(live.id.clone(), Arc::clone(live));
        Ok(())
    }

    fn check_free_source(&self, source: &Path) -> Result<(), RpcError> {
        Self::free_source(&self.jobs.lock().expect("jobs"), source)
    }

    fn free_source(jobs: &HashMap<String, Arc<Live>>, source: &Path) -> Result<(), RpcError> {
        for l in jobs.values() {
            if l.source == source && active(l.st.lock().expect("job").state) {
                return Err(err(
                    code::BUSY,
                    format!(
                        "{} is already being offloaded (job {})",
                        source.display(),
                        l.id
                    ),
                ));
            }
        }
        Ok(())
    }

    fn resolve(&self, req: &OffloadRequest) -> Result<request::Resolved, RpcError> {
        request::resolve(req, &self.cfg.endpoint.presets_dir(), &|| {
            wrangle_io::volumes().map_err(|e| format!("cannot list mounted volumes: {e}"))
        })
        .map_err(|e| err(code::BAD_REQUEST, e))
    }

    fn job_plan(&self, req: OffloadRequest) -> Result<Plan, RpcError> {
        let r = self.resolve(&req)?;
        let journal = Journal::open(&self.cfg.endpoint.journal()).map_err(internal)?;
        let res = wrangle_core::preview(&r.spec, &journal, &RunOptions::default(), &mut |_| {});
        let base = |source: PathBuf| Plan {
            source,
            roots: Vec::new(),
            files: 0,
            bytes: 0,
            mode: r.spec.mode,
            algos: r.spec.algos.clone(),
            copies: r.spec.min_copies as u32,
            tokens: r.spec.tokens.clone(),
            reports: r.formats.clone(),
            warnings: Vec::new(),
            notes: r.notes.clone(),
            refusal: None,
        };
        match res {
            Ok(p) => Ok(Plan {
                roots: p.roots,
                files: p.files as u64,
                bytes: p.bytes,
                algos: p.algos,
                warnings: p.warnings,
                ..base(p.source)
            }),
            Err(JobError::Preflight(e)) => Ok(Plan {
                refusal: Some(Refusal {
                    kind: e.kind().to_string(),
                    message: e.to_string(),
                }),
                ..base(r.spec.source.clone())
            }),
            Err(e) => Err(internal(e)),
        }
    }

    fn job_start(self: &Arc<Self>, req: OffloadRequest) -> Result<Started, RpcError> {
        if self.stopping() {
            return Err(err(code::BUSY, "the daemon is shutting down"));
        }
        let mut r = self.resolve(&req)?;
        r.spec.report_formats = Some(r.formats.iter().map(|f| f.ext().to_string()).collect());
        let source =
            std::fs::canonicalize(&r.spec.source).unwrap_or_else(|_| r.spec.source.clone());
        self.check_free_source(&source)?;
        let id = wrangle_core::journal::new_job_id();
        let live = Arc::new(Live {
            id: id.clone(),
            source,
            control: JobControl::new(),
            formats: r.formats.clone(),
            st: Mutex::new(LiveState {
                state: JobState::Preparing,
                reason: None,
                progress: None,
                refusal: None,
                report: None,
                written: Vec::new(),
                notes: r.notes.clone(),
                exit_code: None,
                created_unix: unix_now(),
                stage_start: Instant::now(),
            }),
        });
        self.admit(&live)?;
        self.bus.publish(Event::JobState {
            job_id: id.clone(),
            state: JobState::Preparing,
            resumed: false,
            reason: None,
            refusal: None,
        });
        self.spawn_job(live, Some(r.spec), Moved::default());
        Ok(Started {
            job_id: id,
            notes: r.notes,
        })
    }

    fn job_resume(self: &Arc<Self>, p: ResumeParams) -> Result<Started, RpcError> {
        let id = p.job_id.as_str();
        let moved = Moved {
            source: p.source.map(PathBuf::from),
            dests: p
                .moved_destinations
                .into_iter()
                .map(|m| (m.destination as usize, PathBuf::from(m.path)))
                .collect(),
        };
        if self.stopping() {
            return Err(err(code::BUSY, "the daemon is shutting down"));
        }
        if let Some(l) = self.live(id) {
            if active(l.st.lock().expect("job").state) {
                return Err(err(code::BUSY, format!("job {id} is already running")));
            }
        }
        let data = self
            .db
            .lock()
            .expect("db")
            .load(id)
            .map_err(internal)?
            .ok_or_else(|| err(code::NOT_FOUND, format!("no such job: {id}")))?;
        if let Some(why) = data.why_not_resumable() {
            return Err(err(code::CANNOT_RESUME, why));
        }
        let source = moved.source.as_ref().unwrap_or(&data.job.source);
        let source = std::fs::canonicalize(source).unwrap_or(source.clone());
        let live = Arc::new(Live {
            id: id.to_string(),
            source,
            control: JobControl::new(),
            formats: stored_formats(&data.job.options),
            st: Mutex::new(LiveState {
                state: JobState::Preparing,
                reason: None,
                progress: None,
                refusal: None,
                report: None,
                written: Vec::new(),
                notes: Vec::new(),
                exit_code: None,
                created_unix: unix_of(data.job.created),
                stage_start: Instant::now(),
            }),
        });
        {
            // One lock for both checks and the insert: two resumes of one job
            // at the same moment start it once.
            let mut jobs = self.jobs.lock().expect("jobs");
            if let Some(l) = jobs.get(id) {
                if active(l.st.lock().expect("job").state) {
                    return Err(err(code::BUSY, format!("job {id} is already running")));
                }
            }
            Self::free_source(&jobs, &live.source)?;
            jobs.insert(id.to_string(), Arc::clone(&live));
        }
        self.bus.publish(Event::JobState {
            job_id: id.to_string(),
            state: JobState::Preparing,
            resumed: true,
            reason: None,
            refusal: None,
        });
        self.spawn_job(live, None, moved);
        Ok(Started {
            job_id: id.to_string(),
            notes: Vec::new(),
        })
    }

    fn job_pause(&self, id: &str) -> Result<Empty, RpcError> {
        if let Some(l) = self.live(id) {
            let mut st = l.st.lock().expect("job");
            if active(st.state) {
                l.control.pause();
                if st.state != JobState::Pausing {
                    st.state = JobState::Pausing;
                    drop(st);
                    self.bus.publish(Event::JobState {
                        job_id: id.to_string(),
                        state: JobState::Pausing,
                        resumed: false,
                        reason: None,
                        refusal: None,
                    });
                }
                return Ok(Empty {});
            }
        }
        self.require_job(id)?;
        Ok(Empty {}) // not running: nothing to pause
    }

    fn job_cancel(&self, id: &str) -> Result<Empty, RpcError> {
        if let Some(l) = self.live(id) {
            let st = l.st.lock().expect("job");
            if active(st.state) {
                l.control.cancel();
                return Ok(Empty {});
            }
        }
        let phase = self.require_job(id)?;
        match phase {
            JobPhase::Paused | JobPhase::Running => {
                // The report of the last run said "paused": it ends as
                // cancelled now.
                let cancel = |r: &mut JobReport| {
                    r.outcome = Outcome::Cancelled;
                    r.reason = Some("cancelled".into());
                };
                {
                    let mut db = self.db.lock().expect("db");
                    db.set_phase(id, JobPhase::Cancelled, Some("cancelled"))
                        .map_err(internal)?;
                    if let Some(mut r) = db.report(id).map_err(internal)? {
                        cancel(&mut r);
                        db.save_report(&r).map_err(internal)?;
                    }
                }
                if let Some(l) = self.live(id) {
                    let mut st = l.st.lock().expect("job");
                    st.state = JobState::Cancelled;
                    st.reason = Some("cancelled".into());
                    st.exit_code = Some(Outcome::Cancelled.exit_code());
                    if let Some(r) = st.report.as_mut() {
                        cancel(r);
                    }
                }
                self.bus.publish(Event::JobState {
                    job_id: id.to_string(),
                    state: JobState::Cancelled,
                    resumed: false,
                    reason: Some("cancelled".into()),
                    refusal: None,
                });
                Ok(Empty {})
            }
            JobPhase::Cancelled => Ok(Empty {}),
            JobPhase::Completed => Err(err(
                code::BAD_REQUEST,
                format!("job {id} already finished; there is nothing to cancel"),
            )),
        }
    }

    /// The journal phase of a job, or `NOT_FOUND`.
    fn require_job(&self, id: &str) -> Result<JobPhase, RpcError> {
        if let Some(l) = self.live(id) {
            if l.st.lock().expect("job").state == JobState::Refused {
                return Err(err(
                    code::BAD_REQUEST,
                    format!("job {id} was refused by preflight; nothing was written"),
                ));
            }
        }
        self.db
            .lock()
            .expect("db")
            .load(id)
            .map_err(internal)?
            .map(|d| d.job.phase)
            .ok_or_else(|| err(code::NOT_FOUND, format!("no such job: {id}")))
    }

    fn job_list(&self, limit: usize) -> Result<Vec<JobInfo>, RpcError> {
        let db = self.db.lock().expect("db");
        let rows = db.list_jobs(limit).map_err(internal)?;
        let mut out: Vec<JobInfo> = rows
            .into_iter()
            .map(|r| {
                let live = self.live(&r.id);
                let report = db.report(&r.id).ok().flatten();
                let outcome = report.map(|x| x.outcome);
                match live {
                    Some(l) => {
                        let st = l.st.lock().expect("job");
                        JobInfo {
                            job_id: r.id,
                            source: r.source,
                            state: st.state,
                            reason: st.reason.clone(),
                            created_unix: r.created_unix,
                            outcome,
                            progress: st.progress.clone(),
                        }
                    }
                    None => JobInfo {
                        job_id: r.id,
                        source: r.source,
                        state: phase_state(&r.phase),
                        reason: r.reason,
                        created_unix: r.created_unix,
                        outcome,
                        progress: None,
                    },
                }
            })
            .collect();
        // Jobs that never reached the journal (refused, failed to start).
        for l in self.jobs.lock().expect("jobs").values() {
            if !out.iter().any(|j| j.job_id == l.id) {
                let st = l.st.lock().expect("job");
                out.push(JobInfo {
                    job_id: l.id.clone(),
                    source: l.source.display().to_string(),
                    state: st.state,
                    reason: st.reason.clone(),
                    created_unix: st.created_unix,
                    outcome: None,
                    progress: st.progress.clone(),
                });
            }
        }
        out.sort_by(|a, b| {
            b.created_unix
                .cmp(&a.created_unix)
                .then(b.job_id.cmp(&a.job_id))
        });
        out.truncate(limit);
        Ok(out)
    }

    fn job_get(&self, id: &str) -> Result<JobDetail, RpcError> {
        let db = self.db.lock().expect("db");
        let data = db.load(id).map_err(internal)?;
        let stored = if data.is_some() {
            db.report(id).map_err(internal)?
        } else {
            None
        };
        drop(db);
        match (self.live(id), data) {
            (Some(l), _) => {
                let st = l.st.lock().expect("job");
                Ok(JobDetail {
                    job_id: id.to_string(),
                    source: l.source.display().to_string(),
                    state: st.state,
                    reason: st.reason.clone(),
                    created_unix: st.created_unix,
                    progress: st.progress.clone(),
                    refusal: st.refusal.clone(),
                    report: st.report.clone().or(stored),
                    reports_written: st.written.clone(),
                    notes: st.notes.clone(),
                    exit_code: st.exit_code,
                })
            }
            (None, Some(d)) => {
                let state = phase_state(d.job.phase.as_str());
                let exit_code = match (&stored, state) {
                    (_, JobState::Cancelled) => Some(5),
                    (Some(r), _) => Some(r.outcome.exit_code()),
                    _ => None,
                };
                Ok(JobDetail {
                    job_id: id.to_string(),
                    source: d.job.source.display().to_string(),
                    state,
                    reason: d.job.reason.clone(),
                    created_unix: unix_of(d.job.created),
                    progress: None,
                    refusal: None,
                    report: stored,
                    reports_written: Vec::new(),
                    notes: Vec::new(),
                    exit_code,
                })
            }
            (None, None) => Err(err(code::NOT_FOUND, format!("no such job: {id}"))),
        }
    }

    // -----------------------------------------------------------------
    // Presets
    // -----------------------------------------------------------------

    fn preset_list(&self) -> Result<Vec<PresetInfo>, RpcError> {
        let dir = self.cfg.endpoint.presets_dir();
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(internal(e)),
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("toml") {
                continue;
            }
            let name = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(match Preset::load(&p) {
                Ok(pr) => PresetInfo {
                    name,
                    display_name: pr.name,
                    color: pr.color,
                    error: None,
                },
                Err(e) => PresetInfo {
                    name,
                    display_name: None,
                    color: None,
                    error: Some(e),
                },
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn preset_file(&self, name: &str) -> Result<PathBuf, RpcError> {
        request::preset_path(&self.cfg.endpoint.presets_dir(), name)
            .map_err(|e| err(code::BAD_REQUEST, e))
    }

    fn preset_get(&self, name: &str) -> Result<Preset, RpcError> {
        let p = self.preset_file(name)?;
        if !p.exists() {
            return Err(err(code::NOT_FOUND, format!("no preset named {name:?}")));
        }
        Preset::load(&p).map_err(|e| err(code::BAD_REQUEST, e))
    }

    fn preset_save(&self, s: PresetSave) -> Result<Empty, RpcError> {
        let p = self.preset_file(&s.name)?;
        s.preset
            .validate()
            .map_err(|e| err(code::BAD_REQUEST, format!("preset: {e}")))?;
        let text = toml::to_string(&s.preset).map_err(internal)?;
        // Round-trip: what is saved must load back identically.
        Preset::parse(&text).map_err(|e| internal(format!("preset does not round-trip: {e}")))?;
        let dir = self.cfg.endpoint.presets_dir();
        std::fs::create_dir_all(&dir).map_err(internal)?;
        let tmp = dir.join(format!(".{}.tmp", s.name));
        std::fs::write(&tmp, text).map_err(internal)?;
        std::fs::rename(&tmp, &p).map_err(internal)?;
        Ok(Empty {})
    }

    fn preset_delete(&self, name: &str) -> Result<Empty, RpcError> {
        let p = self.preset_file(name)?;
        match std::fs::remove_file(&p) {
            Ok(()) => Ok(Empty {}),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(err(code::NOT_FOUND, format!("no preset named {name:?}")))
            }
            Err(e) => Err(internal(e)),
        }
    }

    // -----------------------------------------------------------------
    // Folder verification
    // -----------------------------------------------------------------

    fn verify_start(self: &Arc<Self>, path: PathBuf) -> Result<VerifyStarted, RpcError> {
        if self.stopping() {
            return Err(err(code::BUSY, "the daemon is shutting down"));
        }
        if !path.is_absolute() {
            return Err(err(code::BAD_REQUEST, "path must be absolute"));
        }
        let task_id = format!(
            "verify-{}-{}",
            unix_now(),
            self.task_ids.fetch_add(1, Ordering::Relaxed)
        );
        let verify = Arc::new(Verify {
            task: Mutex::new(VerifyTask {
                task_id: task_id.clone(),
                path: path.clone(),
                state: VerifyState::Running,
                files_done: 0,
                error: None,
                result: None,
            }),
            cancel: AtomicBool::new(false),
        });
        self.prune();
        self.verifies
            .lock()
            .expect("verifies")
            .insert(task_id.clone(), Arc::clone(&verify));
        let d = Arc::clone(self);
        let id = task_id.clone();
        let h = std::thread::Builder::new()
            .name(format!("wrangled-{task_id}"))
            .spawn(move || d.run_verify(id, path, verify))
            .map_err(internal)?;
        self.workers.lock().expect("workers").push(h);
        self.update_power();
        Ok(VerifyStarted { task_id })
    }

    fn verify(&self, id: &str) -> Result<Arc<Verify>, RpcError> {
        self.verifies
            .lock()
            .expect("verifies")
            .get(id)
            .cloned()
            .ok_or_else(|| err(code::NOT_FOUND, format!("no verify task {id}")))
    }

    fn verify_cancel(&self, id: &str) -> Result<Empty, RpcError> {
        let v = self.verify(id)?;
        let state = v.task.lock().expect("task").state;
        match state {
            VerifyState::Running => {
                v.cancel.store(true, Ordering::SeqCst);
                Ok(Empty {})
            }
            VerifyState::Cancelled => Ok(Empty {}),
            _ => Err(err(
                code::BAD_REQUEST,
                format!("{id} already finished; there is nothing to cancel"),
            )),
        }
    }

    fn run_verify(self: Arc<Self>, id: String, path: PathBuf, v: Arc<Verify>) {
        let task = &v.task;
        let mut n = 0u64;
        let mut last = Instant::now() - Duration::from_secs(1);
        let on_file = |p: &Path| {
            n += 1;
            task.lock().expect("task").files_done = n;
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                self.bus.publish(Event::VerifyProgress {
                    task_id: id.clone(),
                    files_done: n,
                    current: p.display().to_string(),
                });
            }
        };
        let res = wrangle_core::verify_folder_until(&path, on_file, &|| {
            v.cancel.load(Ordering::SeqCst) || self.stop_verifies.load(Ordering::SeqCst)
        });
        let (state, code) = {
            let mut t = task.lock().expect("task");
            match res {
                Ok(Some(r)) => {
                    let ok = r.is_ok();
                    t.result = Some(VerifyResult {
                        ok,
                        verified: r.verified.len() as u64,
                        missing: r.missing.clone(),
                        new_files: r.new_files.clone(),
                        size_mismatches: r
                            .size_mismatches
                            .iter()
                            .map(|m| wrangle_api::SizeMismatch {
                                path: m.path.clone(),
                                expected: m.expected,
                                actual: m.actual,
                            })
                            .collect(),
                        hash_mismatches: r
                            .hash_mismatches
                            .iter()
                            .map(|m| wrangle_api::HashMismatch {
                                path: m.path.clone(),
                                format: m.format.clone(),
                                expected: m.expected.clone(),
                                actual: m.actual.clone(),
                            })
                            .collect(),
                        unverifiable: r.unverifiable.clone(),
                        read_errors: r
                            .read_errors
                            .iter()
                            .map(|e| wrangle_api::ReadError {
                                path: e.path.clone(),
                                error: e.message.clone(),
                            })
                            .collect(),
                        chain_issues: r
                            .chain_issues
                            .iter()
                            .map(|c| format!("{}: {}", c.history, c.issue))
                            .collect(),
                        reference_issues: r
                            .reference_issues
                            .iter()
                            .map(|c| format!("{c:?}"))
                            .collect(),
                        report: r.to_string(),
                    });
                    t.state = if ok {
                        VerifyState::Ok
                    } else {
                        VerifyState::Mismatch
                    };
                    (t.state, if ok { 0 } else { 3 })
                }
                Ok(None) if v.cancel.load(Ordering::SeqCst) => {
                    t.error = Some("cancelled before it finished".into());
                    t.state = VerifyState::Cancelled;
                    (VerifyState::Cancelled, 5)
                }
                Ok(None) => {
                    t.error = Some("stopped before it finished: the daemon was shut down".into());
                    t.state = VerifyState::Error;
                    (VerifyState::Error, 1)
                }
                Err(e) => {
                    t.error = Some(e.to_string());
                    t.state = VerifyState::Error;
                    (VerifyState::Error, 1)
                }
            }
        };
        self.bus.publish(Event::VerifyDone {
            task_id: id,
            state,
            exit_code: code,
        });
        self.touch();
        self.update_power();
        self.maybe_wake();
    }

    fn status(&self) -> DaemonStatus {
        DaemonStatus {
            api_version: API_VERSION.into(),
            daemon_version: VERSION.into(),
            pid: std::process::id(),
            data_dir: self.cfg.endpoint.data_dir.clone(),
            started_unix: self.started_unix,
            active_jobs: self.active_jobs(),
            active_verify_tasks: self.active_verifies(),
            clients: self.clients.load(Ordering::SeqCst),
            last_seq: self.bus.last_seq(),
        }
    }
}

/// The handler wraps the shared daemon so methods that spawn work can clone
/// the `Arc`.
pub(crate) struct DaemonHandler(pub Arc<Daemon>);

impl Handler for DaemonHandler {
    fn connected(&self, _c: &Conn) {
        self.0.clients.fetch_add(1, Ordering::SeqCst);
        self.0.touch();
    }

    fn disconnected(&self, c: &Conn) {
        self.0.bus.unsubscribe(c.id);
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }

    fn should_stop(&self) -> bool {
        self.0.stopping() && !self.0.busy()
    }

    fn handle(&self, conn: &Conn, m: &str, p: Value) -> Result<Value, RpcError> {
        let d = &self.0;
        match m {
            method::HELLO => {
                let h: HelloParams = params(p)?;
                server::hello(conn, &h)?;
                result(Hello {
                    api_version: API_VERSION.into(),
                    daemon_version: VERSION.into(),
                    pid: std::process::id(),
                    data_dir: d.cfg.endpoint.data_dir.clone(),
                })
            }
            method::DAEMON_STATUS => result(d.status()),
            method::DAEMON_SHUTDOWN => {
                let s: ShutdownParams = params(p)?;
                if d.busy() && !s.force {
                    return Err(err(
                        code::BUSY,
                        "jobs or verifications are running; pass force to pause the jobs, \
                         stop the verifications and shut down",
                    ));
                }
                d.request_stop(s.force);
                result(Empty {})
            }
            method::SUBSCRIBE => {
                let s: SubscribeParams = params(p)?;
                result(d.bus.subscribe(conn.id, &s, conn.tx.clone()))
            }
            method::UNSUBSCRIBE => {
                d.bus.unsubscribe(conn.id);
                result(Empty {})
            }
            method::JOB_PLAN => result(d.job_plan(params(p)?)?),
            method::JOB_START => result(d.job_start(params(p)?)?),
            method::JOB_PAUSE => result(d.job_pause(&params::<JobRef>(p)?.job_id)?),
            method::JOB_RESUME => result(d.job_resume(params::<ResumeParams>(p)?)?),
            method::JOB_CANCEL => result(d.job_cancel(&params::<JobRef>(p)?.job_id)?),
            method::JOB_LIST => {
                let l: ListParams = params(p)?;
                result(d.job_list(l.limit.unwrap_or(20).max(1) as usize)?)
            }
            method::JOB_GET => result(d.job_get(&params::<JobRef>(p)?.job_id)?),
            method::CARD_LIST => {
                let c: CardListParams = params(p)?;
                let since = c.since_unix.unwrap_or_else(|| unix_now() - 86_400);
                let cards =
                    d.db.lock()
                        .expect("db")
                        .cards(since, c.limit.unwrap_or(100).max(1) as usize)
                        .map_err(internal)?;
                result(cards)
            }
            method::CARD_STATUS => {
                let c: CardRef = params(p)?;
                let card =
                    d.db.lock()
                        .expect("db")
                        .card(&c.fingerprint)
                        .map_err(internal)?
                        .ok_or_else(|| err(code::NOT_FOUND, "no card with that fingerprint"))?;
                result(card)
            }
            method::VOLUME_LIST => result(wrangle_io::volumes().map_err(internal)?),
            method::PRESET_LIST => result(d.preset_list()?),
            method::PRESET_GET => result(d.preset_get(&params::<PresetName>(p)?.name)?),
            method::PRESET_SAVE => result(d.preset_save(params(p)?)?),
            method::PRESET_DELETE => result(d.preset_delete(&params::<PresetName>(p)?.name)?),
            method::VERIFY_START => result(d.verify_start(params::<VerifyParams>(p)?.path)?),
            method::VERIFY_GET => {
                let v = d.verify(&params::<VerifyRef>(p)?.task_id)?;
                let t = v.task.lock().expect("task").clone();
                result(t)
            }
            method::VERIFY_CANCEL => result(d.verify_cancel(&params::<VerifyRef>(p)?.task_id)?),
            method::CATALOG_SEARCH => {
                let s: SearchParams = params(p)?;
                let hits =
                    d.db.lock()
                        .expect("db")
                        .find(&s.query, s.limit.unwrap_or(50).max(1) as usize)
                        .map_err(internal)?;
                result(hits)
            }
            other => Err(err(
                code::METHOD_NOT_FOUND,
                format!("unknown method {other:?}"),
            )),
        }
    }
}
