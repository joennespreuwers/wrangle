//! Following a job (or verify task) through the daemon's event stream, and
//! the end-of-job output.

use crate::conn;
use crate::render::{human, print_reports, print_summary};
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use wrangle_api::client::{Client, ClientError};
use wrangle_api::{
    method, Empty, Event, EventEnvelope, JobDetail, JobRef, JobState, OffloadRequest, ResumeParams,
    Stage, Started, SubscribeParams, Subscribed, Topic, VerifyRef, VerifyTask,
};

static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
static CURRENT: OnceLock<Mutex<Option<Task>>> = OnceLock::new();

/// What Ctrl-C acts on.
#[derive(Clone)]
enum Task {
    Job(String),
    Verify(String),
}

/// Ctrl-C once: pause the job (it stays resumable). Twice: stop watching;
/// the job is pausing in the daemon anyway. A verification can't be paused,
/// so Ctrl-C stops it.
fn install_ctrlc(task: Task) {
    let cur = CURRENT.get_or_init(|| Mutex::new(None));
    *cur.lock().expect("current job") = Some(task);
    let _ = ctrlc::set_handler(move || {
        if INTERRUPTS.fetch_add(1, Ordering::SeqCst) > 0 {
            std::process::exit(130);
        }
        let task = CURRENT
            .get()
            .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
        let Some(task) = task else { return };
        let verb = match &task {
            Task::Job(_) => "pause",
            Task::Verify(_) => "cancel",
        };
        match &task {
            Task::Job(_) => {
                eprintln!("\npausing at the next safe point… (Ctrl-C again to stop watching)")
            }
            Task::Verify(_) => {
                eprintln!("\nstopping the verification… (Ctrl-C again to stop watching)")
            }
        }
        let ep = wrangle_api::endpoint::Endpoint::from_env();
        match Client::connect(&ep, conn::CLIENT) {
            Ok(mut c) => {
                let r = match task {
                    Task::Job(id) => c.call::<_, Empty>(method::JOB_PAUSE, &JobRef { job_id: id }),
                    Task::Verify(id) => {
                        c.call::<_, Empty>(method::VERIFY_CANCEL, &VerifyRef { task_id: id })
                    }
                };
                if let Err(e) = r {
                    eprintln!("cannot {verb}: {e}");
                }
            }
            Err(e) => eprintln!("cannot {verb}: {e}"),
        }
    });
}

fn subscribe_jobs(
    c: &mut Client,
    job: Option<&str>,
    since: Option<u64>,
) -> Result<Subscribed, ClientError> {
    c.call(
        method::SUBSCRIBE,
        &SubscribeParams {
            topics: vec![Topic::Jobs],
            job_id: job.map(String::from),
            since_seq: since,
        },
    )
}

/// Starts an offload and follows it to the end.
pub fn start(c: &mut Client, req: &OffloadRequest, detach: bool, json: bool) -> ExitCode {
    // Subscribe first, so no event of the new job is missed.
    if let Err(e) = subscribe_jobs(c, None, None) {
        return conn::fail(&e.to_string(), json);
    }
    let started: Started = match c.call(method::JOB_START, req) {
        Ok(s) => s,
        Err(ClientError::Rpc(e)) if e.code == wrangle_api::code::BAD_REQUEST => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "usage_error", "error": e.message })
                );
            } else {
                eprintln!("{}", e.message);
            }
            return ExitCode::from(1);
        }
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    if !json {
        for n in &started.notes {
            eprintln!("  WARNING: {n}");
        }
    }
    if detach {
        return detached(&started.job_id, json);
    }
    follow(c, &started.job_id, json)
}

fn detached(id: &str, json: bool) -> ExitCode {
    if json {
        println!(
            "{}",
            serde_json::json!({ "job_id": id, "outcome": "started" })
        );
    } else {
        println!("started job {id}; follow it with: wrangle watch {id}");
    }
    ExitCode::SUCCESS
}

pub fn resume(c: &mut Client, p: ResumeParams, detach: bool, json: bool) -> ExitCode {
    let id = p.job_id.clone();
    let id = id.as_str();
    if let Err(e) = subscribe_jobs(c, Some(id), None) {
        return conn::fail(&e.to_string(), json);
    }
    if let Err(e) = c.call::<_, Started>(method::JOB_RESUME, &p) {
        return conn::fail(&e.to_string(), json);
    }
    if detach {
        return detached(id, json);
    }
    follow(c, id, json)
}

/// Renders events of `id` until it finishes, then prints the result.
pub fn follow(c: &mut Client, id: &str, json: bool) -> ExitCode {
    install_ctrlc(Task::Job(id.to_string()));
    let mut r = Renderer::new(json);
    loop {
        match c.next_event(None) {
            Ok(Some(e)) => {
                if e.event.owner() != Some(id) {
                    continue;
                }
                r.render(&e.event);
                if matches!(e.event, Event::JobFinished { .. }) {
                    break;
                }
            }
            Ok(None) => {}
            Err(e) => return conn::fail(&lost(id, &e), json),
        }
    }
    r.clear();
    finish(c, id, json)
}

/// Starts a job and waits for it to end, rendering its live output (unless
/// `json`); returns its final detail. Used by `bench`.
pub fn run_to_end(c: &mut Client, req: &OffloadRequest, json: bool) -> Result<JobDetail, String> {
    subscribe_jobs(c, None, None).map_err(|e| e.to_string())?;
    let started: Started = c.call(method::JOB_START, req).map_err(|e| e.to_string())?;
    let id = started.job_id;
    install_ctrlc(Task::Job(id.clone()));
    let mut r = Renderer::new(json);
    loop {
        match c.next_event(None) {
            Ok(Some(e)) if e.event.owner() == Some(id.as_str()) => {
                r.render(&e.event);
                if matches!(e.event, Event::JobFinished { .. }) {
                    break;
                }
            }
            Ok(_) => {}
            Err(e) => return Err(lost(&id, &e)),
        }
    }
    r.clear();
    c.call(method::JOB_GET, &JobRef { job_id: id })
        .map_err(|e| e.to_string())
}

/// The daemon went away mid-job: the job stopped, and its progress is in
/// the journal.
fn lost(id: &str, e: &dyn std::fmt::Display) -> String {
    format!(
        "lost the daemon ({e}). Job {id} stopped where it was and is not safe to \
         format; continue it with `wrangle resume {id}`"
    )
}

/// Prints how a job ended and returns its exit code.
fn finish(c: &mut Client, id: &str, json: bool) -> ExitCode {
    let d: JobDetail = match c.call(
        method::JOB_GET,
        &JobRef {
            job_id: id.to_string(),
        },
    ) {
        Ok(d) => d,
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    print_detail(&d, json)
}

fn print_detail(d: &JobDetail, json: bool) -> ExitCode {
    match (d.state, &d.report) {
        (JobState::Refused, _) => {
            let (kind, msg) = d
                .refusal
                .as_ref()
                .map(|r| (r.kind.clone(), r.message.clone()))
                .unwrap_or_default();
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "preflight_refused", "kind": kind, "error": msg })
                );
            } else {
                eprintln!("\npreflight refused, nothing was written:\n  {msg}");
            }
            ExitCode::from(4)
        }
        (JobState::Error, _) | (_, None) => {
            let msg = d.reason.clone().unwrap_or_else(|| {
                format!("job {} has no report yet (state {:?})", d.job_id, d.state)
            });
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "error", "error": msg })
                );
            } else {
                eprintln!("\n{msg}");
            }
            ExitCode::from(1)
        }
        (_, Some(report)) => {
            if json {
                // The report, plus where its files were written.
                let mut v = serde_json::to_value(report).expect("report serialises");
                if let Some(o) = v.as_object_mut() {
                    o.insert(
                        "reports_written".into(),
                        serde_json::to_value(&d.reports_written).expect("paths serialise"),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&v).expect("json"));
            } else {
                print_summary(report);
            }
            print_reports(&d.reports_written, json);
            let code = d.exit_code.unwrap_or_else(|| report.outcome.exit_code());
            ExitCode::from(code.clamp(0, 255) as u8)
        }
    }
}

fn active(s: JobState) -> bool {
    matches!(
        s,
        JobState::Preparing | JobState::Running | JobState::Pausing
    )
}

/// `wrangle watch`: replays what the daemon still buffers for the job, then
/// follows it live (or shows how it ended).
pub fn watch(c: &mut Client, id: &str, raw: bool, json: bool) -> ExitCode {
    if let Err(e) = subscribe_jobs(c, Some(id), Some(0)) {
        return conn::fail(&e.to_string(), json);
    }
    let d: JobDetail = match c.call(
        method::JOB_GET,
        &JobRef {
            job_id: id.to_string(),
        },
    ) {
        Ok(d) => d,
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    let mut r = Renderer::new(json || raw);
    let live = active(d.state);
    let mut out = std::io::stdout();
    loop {
        // Not running: only drain what is buffered.
        let wait = if live {
            None
        } else {
            Some(Duration::from_millis(300))
        };
        match c.next_event(wait) {
            Ok(Some(e)) => {
                if raw {
                    let _ = writeln!(out, "{}", serde_json::to_string(&e).expect("event"));
                } else {
                    r.render(&e.event);
                }
                if matches!(e.event, Event::JobFinished { .. }) {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return conn::fail(&lost(id, &e), json),
        }
    }
    r.clear();
    if raw {
        let d: JobDetail = match c.call(
            method::JOB_GET,
            &JobRef {
                job_id: id.to_string(),
            },
        ) {
            Ok(d) => d,
            Err(e) => return conn::fail(&e.to_string(), json),
        };
        let _ = writeln!(out, "{}", serde_json::json!({ "job_detail": d }));
        return ExitCode::SUCCESS;
    }
    finish(c, id, json)
}

pub fn control(c: &mut Client, m: &str, id: &str, json: bool) -> ExitCode {
    match c.call::<_, Empty>(
        m,
        &JobRef {
            job_id: id.to_string(),
        },
    ) {
        Ok(_) => {
            let pause = m == method::JOB_PAUSE;
            // The daemon accepts both for a job that isn't running and does
            // nothing: say so, instead of "pausing" a finished job.
            let state = c
                .call::<_, JobDetail>(
                    method::JOB_GET,
                    &JobRef {
                        job_id: id.to_string(),
                    },
                )
                .map(|d| d.state);
            let took = match state {
                Ok(JobState::Pausing | JobState::Paused) => true,
                Ok(JobState::Cancelled) => !pause,
                Ok(JobState::Preparing | JobState::Running) => true,
                Ok(_) => false,
                Err(_) => true,
            };
            if !took {
                let state = state
                    .ok()
                    .and_then(|s| serde_json::to_value(s).ok())
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let what = if pause { "pause" } else { "cancel" };
                return conn::fail(&format!("job {id} is {state}: nothing to {what}"), json);
            }
            let verb = if pause { "pausing" } else { "cancelling" };
            if json {
                println!("{}", serde_json::json!({ "job_id": id, "outcome": verb }));
            } else {
                println!("{verb} job {id}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => conn::fail(&e.to_string(), json),
    }
}

/// `wrangle cancel <verify task>`.
pub fn cancel_verify(c: &mut Client, id: &str, json: bool) -> ExitCode {
    match c.call::<_, Empty>(
        method::VERIFY_CANCEL,
        &VerifyRef {
            task_id: id.to_string(),
        },
    ) {
        Ok(_) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "task_id": id, "outcome": "cancelling" })
                );
            } else {
                println!("cancelling {id}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => conn::fail(&e.to_string(), json),
    }
}

/// Follows a verify task to the end and returns its final state.
pub fn verify_task(c: &mut Client, task: &str, json: bool) -> Result<VerifyTask, ClientError> {
    let _: Subscribed = c.call(
        method::SUBSCRIBE,
        &SubscribeParams {
            topics: vec![Topic::Verify],
            job_id: Some(task.to_string()),
            since_seq: Some(0),
        },
    )?;
    install_ctrlc(Task::Verify(task.to_string()));
    let tty = std::io::stderr().is_terminal() && !json;
    loop {
        match c.next_event(None)? {
            Some(EventEnvelope {
                event:
                    Event::VerifyProgress {
                        files_done,
                        current,
                        ..
                    },
                ..
            }) if tty => {
                let name = std::path::Path::new(&current)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(current);
                eprint!("\r\x1b[K  {files_done} {name}");
            }
            Some(EventEnvelope {
                event: Event::VerifyDone { .. },
                ..
            }) => break,
            _ => {}
        }
    }
    if tty {
        eprint!("\r\x1b[K");
    }
    c.call(
        method::VERIFY_GET,
        &VerifyRef {
            task_id: task.to_string(),
        },
    )
}

/// Live output on stderr, exactly like the in-process CLI printed it.
struct Renderer {
    quiet: bool,
    tty: bool,
}

impl Renderer {
    fn new(json: bool) -> Renderer {
        Renderer {
            quiet: json,
            tty: std::io::stderr().is_terminal() && !json,
        }
    }

    fn clear(&self) {
        if self.tty {
            eprint!("\r\x1b[K");
        }
    }

    fn render(&mut self, e: &Event) {
        if self.quiet {
            return;
        }
        let mut err = std::io::stderr();
        let clear = if self.tty { "\r\x1b[K" } else { "" };
        match e {
            Event::JobState {
                job_id,
                state: JobState::Running,
                resumed,
                ..
            } => {
                let verb = if *resumed { "resuming" } else { "job" };
                let _ = writeln!(err, "{clear}{verb} {job_id}");
            }
            Event::JobState {
                state: JobState::Paused | JobState::Cancelled,
                reason: Some(reason),
                ..
            } => {
                let _ = writeln!(err, "{clear}  stopped: {reason}");
            }
            Event::JobStage { stage, .. } => {
                if !matches!(stage, Stage::Done) {
                    let _ = writeln!(err, "{clear}{}", format!("{stage:?}").to_lowercase());
                } else {
                    let _ = write!(err, "{clear}");
                }
            }
            Event::JobScanned {
                files,
                bytes,
                ignored,
                ..
            } => {
                let _ = writeln!(
                    err,
                    "  {files} files, {}, {ignored} OS junk ignored",
                    human(*bytes as f64)
                );
            }
            Event::PreflightWarning { warning, .. } => {
                let _ = writeln!(err, "{clear}  WARNING: {warning}");
            }
            Event::JobProgress { progress: p, .. } if self.tty => {
                let pct = if p.total_bytes > 0 {
                    p.done_bytes as f64 * 100.0 / p.total_bytes as f64
                } else {
                    100.0
                };
                let _ = write!(
                    err,
                    "{clear}  {:?} {pct:5.1}%  {} / {}  {}/s",
                    p.stage,
                    human(p.done_bytes as f64),
                    human(p.total_bytes as f64),
                    human(p.bytes_per_sec)
                );
            }
            Event::FileFailed {
                path,
                destination,
                reason,
                ..
            } => {
                let where_ =
                    destination.map_or("source".to_string(), |d| format!("destination {}", d + 1));
                let _ = writeln!(err, "{clear}  FAILED {path} [{where_}]: {reason}");
            }
            Event::JobRetry {
                path,
                destination,
                attempt,
                reason,
                ..
            } => {
                let where_ =
                    destination.map_or("source".to_string(), |d| format!("destination {}", d + 1));
                let _ = writeln!(err, "{clear}  retry #{attempt} {path} [{where_}]: {reason}");
            }
            Event::DestinationUnavailable {
                destination,
                reason,
                ..
            } => {
                let _ = writeln!(
                    err,
                    "{clear}  DESTINATION {} UNAVAILABLE: {reason}",
                    destination + 1
                );
            }
            _ => {}
        }
    }
}
