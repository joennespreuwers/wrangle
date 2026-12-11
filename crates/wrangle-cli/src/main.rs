//! `wrangle`: verified multi-destination offloads.
//!
//! A thin client of the Wrangle daemon (`wrangled`, plan §2.2): every
//! command is an API call. The daemon is started on first use and keeps
//! running offloads when this command exits.

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use wrangle_api::endpoint::absolute;
use wrangle_api::{
    method, Empty, JobInfo, ListParams, VerifyParams, VerifyResult, VerifyStarted, VerifyState,
};

mod bench;
mod conn;
mod daemon_cmd;
mod find;
mod follow;
mod offload;
mod render;

pub(crate) use render::human;

#[derive(Parser)]
#[command(
    name = "wrangle",
    version,
    about = "Verified multi-destination media offloads",
    after_help = "Exit codes: 0 all verified, 1 usage/internal error, 2 partial (a destination \
                  dropped out; resume to finish), 3 failed, 4 preflight refused (nothing written), \
                  5 paused or cancelled (resume to finish). Exit code 0 does not mean SAFE TO \
                  FORMAT: check the verdict line (or `safe_to_format` in --json).\n\n\
                  Offloads run in the Wrangle daemon (wrangled), which starts on first use. \
                  Closing this terminal does not stop an offload: see `wrangle status` and \
                  `wrangle watch`. Set WRANGLE_HOME to use another data folder (journal, \
                  presets, reports)."
)]
struct Cli {
    /// Print JSON on stdout instead of a summary.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Copy a card (or any folder) to one or more destinations and verify.
    ///
    /// The source is copied into `<dest>/<path>/<card>/` on every
    /// destination. `<path>` comes from `--path` (tokens) or the preset;
    /// `<card>` is the source folder's name, or `--name`. Press Ctrl-C once to pause (resumable), twice to stop
    /// watching (the job pauses anyway).
    Offload(offload::OffloadArgs),
    /// Search every job ever run for a clip: which drives hold it, verified
    /// or not. Substring match, or a pattern with * and ?.
    Find {
        query: String,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
    },
    /// Reproducible speed test: offload a source (or generated test data)
    /// to each destination with the real engine, report MB/s, clean up.
    Bench(bench::BenchArgs),
    /// Continue a paused, interrupted or partial job.
    Resume {
        /// The job id printed by `offload` (see `wrangle status`).
        job_id: String,
        /// Start it and return; follow it with `wrangle watch`.
        #[arg(long)]
        detach: bool,
    },
    /// Follow a running job (or show how a finished one ended).
    Watch {
        job_id: String,
        /// Print the raw event stream (JSON Lines) and a final job snapshot:
        /// a recording for `wrangled --replay`.
        #[arg(long)]
        raw: bool,
    },
    /// Pause a running job at the next safe point (resumable).
    Pause { job_id: String },
    /// Stop a running or paused job for good, or a running verification.
    Cancel {
        /// A job id, or a verify task id (`wrangle daemon status` lists both).
        job_id: String,
    },
    /// Re-check a folder against its ASC MHL history, reading every file
    /// uncached (e.g. a backup drive, months later). Ctrl-C stops it.
    Verify {
        /// The folder that contains `ascmhl/`.
        path: PathBuf,
    },
    /// List mounted volumes with their labels and UUIDs, for naming
    /// destinations in a preset by drive rather than by path.
    Volumes,
    /// List recent jobs and their state.
    Status {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// The background daemon: status, stop, or install it as a login item.
    Daemon {
        #[command(subcommand)]
        cmd: daemon_cmd::DaemonCmd,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Cmd::Daemon { cmd } = cli.cmd {
        return daemon_cmd::run(cmd, cli.json);
    }
    let mut c = match conn::connect() {
        Ok(c) => c,
        Err(code) => return code,
    };
    match cli.cmd {
        Cmd::Offload(args) => offload::offload(&mut c, args, cli.json),
        Cmd::Resume { job_id, detach } => follow::resume(&mut c, &job_id, detach, cli.json),
        Cmd::Watch { job_id, raw } => follow::watch(&mut c, &job_id, raw, cli.json),
        Cmd::Pause { job_id } => follow::control(&mut c, method::JOB_PAUSE, &job_id, cli.json),
        Cmd::Cancel { job_id } if job_id.starts_with("verify-") => {
            follow::cancel_verify(&mut c, &job_id, cli.json)
        }
        Cmd::Cancel { job_id } => follow::control(&mut c, method::JOB_CANCEL, &job_id, cli.json),
        Cmd::Find { query, limit } => find::find(&mut c, &query, limit, cli.json),
        Cmd::Bench(args) => bench::bench(&mut c, args, cli.json),
        Cmd::Status { limit } => status(&mut c, limit, cli.json),
        Cmd::Verify { path } => verify(&mut c, &path, cli.json),
        Cmd::Volumes => volumes(&mut c, cli.json),
        Cmd::Daemon { .. } => unreachable!(),
    }
}

fn volumes(c: &mut wrangle_api::client::Client, json: bool) -> ExitCode {
    let vols: Vec<wrangle_api::Volume> = match c.call(method::VOLUME_LIST, &Empty {}) {
        Ok(v) => v,
        Err(e) => return conn::fail(&format!("cannot list volumes: {e}"), json),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&vols).expect("json"));
        return ExitCode::SUCCESS;
    }
    let w = vols
        .iter()
        .map(|v| v.label.as_deref().unwrap_or("-").chars().count())
        .max()
        .unwrap_or(5)
        .max(5);
    println!("{:<w$}  {:<38}  {:<8}  MOUNTED AT", "LABEL", "UUID", "FS");
    for v in &vols {
        let fs = serde_json::to_value(&v.fs)
            .ok()
            .and_then(|x| x.as_str().map(String::from))
            .unwrap_or_else(|| format!("{:?}", v.fs));
        println!(
            "{:<w$}  {:<38}  {:<8}  {}",
            v.label.as_deref().unwrap_or("-"),
            v.uuid.as_deref().unwrap_or("-"),
            fs,
            v.mount.display()
        );
    }
    println!(
        "\nIn a preset: destinations = [{{ volume = \"LABEL\" }}, {{ uuid = \"UUID\", path = \"Offloads\" }}]"
    );
    ExitCode::SUCCESS
}

fn verify(c: &mut wrangle_api::client::Client, path: &std::path::Path, json: bool) -> ExitCode {
    let path = absolute(path);
    let started: VerifyStarted =
        match c.call(method::VERIFY_START, &VerifyParams { path: path.clone() }) {
            Ok(s) => s,
            Err(e) => return conn::fail(&format!("cannot verify {}: {e}", path.display()), json),
        };
    let task = match follow::verify_task(c, &started.task_id, json) {
        Ok(t) => t,
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    if task.state == VerifyState::Cancelled {
        if json {
            println!("{}", serde_json::json!({ "outcome": "cancelled" }));
        } else {
            println!(
                "CANCELLED at file {}: no verdict. Run it again to check the whole folder.",
                task.files_done
            );
        }
        return ExitCode::from(5);
    }
    let report: VerifyResult = match (task.result, task.error) {
        (Some(r), _) => r,
        (None, e) => {
            let e = e.unwrap_or_else(|| "unknown error".into());
            if json {
                println!("{}", serde_json::json!({ "ok": false, "error": e }));
            } else {
                eprintln!("cannot verify {}: {e}", path.display());
            }
            return ExitCode::from(1);
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report).expect("json"));
    } else {
        println!("{}", report.report);
        if report.ok {
            println!("\nOK: {} file(s) match the MHL history.", report.verified);
        } else {
            println!("\nFAILED: the folder does not match its MHL history.");
        }
    }
    ExitCode::from(if report.ok { 0 } else { 3 })
}

fn status(c: &mut wrangle_api::client::Client, limit: usize, json: bool) -> ExitCode {
    let jobs: Vec<JobInfo> = match c.call(
        method::JOB_LIST,
        &ListParams {
            limit: Some(limit as u32),
        },
    ) {
        Ok(j) => j,
        Err(e) => return conn::fail(&format!("cannot list jobs: {e}"), json),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&jobs).expect("json"));
        return ExitCode::SUCCESS;
    }
    if jobs.is_empty() {
        println!("no jobs yet");
    }
    for j in jobs {
        let state = serde_json::to_value(j.state)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        let outcome = match (j.state, j.outcome) {
            (wrangle_api::JobState::Finished, Some(o)) => {
                format!("  {}", format!("{o:?}").to_lowercase())
            }
            _ => String::new(),
        };
        let progress = j
            .progress
            .map(|p| {
                let pct = if p.total_bytes > 0 {
                    p.done_bytes as f64 * 100.0 / p.total_bytes as f64
                } else {
                    100.0
                };
                format!("  {:?} {pct:.0}%", p.stage).to_lowercase()
            })
            .unwrap_or_default();
        let reason = j.reason.map(|r| format!("  ({r})")).unwrap_or_default();
        println!(
            "{}  {:<9}  {}{outcome}{progress}{reason}",
            j.job_id, state, j.source
        );
    }
    ExitCode::SUCCESS
}
