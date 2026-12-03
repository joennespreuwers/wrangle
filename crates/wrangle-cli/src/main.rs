//! `wrangle`: verified multi-destination offloads.

use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
use wrangle_core::journal::Journal;
use wrangle_core::{
    DestStatus, DestinationState, Event, JobError, JobReport, Outcome, RunOptions, Stage,
    VerifyMode,
};
use wrangle_report::Format;

mod bench;
mod find;
mod offload;

#[derive(Parser)]
#[command(
    name = "wrangle",
    version,
    about = "Verified multi-destination media offloads",
    after_help = "Exit codes: 0 all verified, 1 usage/internal error, 2 partial (a destination \
                  dropped out; resume to finish), 3 failed, 4 preflight refused (nothing written), \
                  5 paused or cancelled (resume to finish). Exit code 0 does not mean SAFE TO \
                  FORMAT: check the verdict line (or `safe_to_format` in --json)."
)]
struct Cli {
    /// Journal database (default: per-user data folder, or $WRANGLE_HOME).
    #[arg(long, global = true, value_name = "PATH")]
    journal: Option<PathBuf>,
    /// Print the full job report as JSON on stdout instead of a summary.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Copy a card (or any folder) to one or more destinations and verify.
    ///
    /// The source is copied into `<dest>/<path>/<source folder name>/` on
    /// every destination, where `<path>` comes from `--path` (tokens) or the
    /// preset. Press Ctrl-C once to pause (resumable), twice to quit.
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
    },
    /// Re-check a folder against its ASC MHL history, reading every file
    /// uncached (e.g. a backup drive, months later).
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let journal_path = cli
        .journal
        .clone()
        .unwrap_or_else(wrangle_core::journal::default_path);
    // Reports library: next to the journal.
    let library = journal_path
        .parent()
        .map(|p| p.join("reports"))
        .unwrap_or_else(|| PathBuf::from("reports"));
    let mut journal = match Journal::open(&journal_path) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("cannot open journal {}: {e}", journal_path.display());
            return ExitCode::from(1);
        }
    };

    match cli.cmd {
        Cmd::Offload(args) => offload::offload(args, &mut journal, &library, cli.json),
        Cmd::Resume { job_id } => run(cli.json, &Format::ALL, Some(&library), |opts, on_event| {
            wrangle_core::resume(&job_id, &mut journal, opts, on_event)
        }),
        Cmd::Find { query, limit } => find::find(&journal, &query, limit, cli.json),
        Cmd::Bench(args) => bench::bench(args, cli.json),
        Cmd::Status { limit } => status(&journal, limit, cli.json),
        Cmd::Verify { path } => verify(&path, cli.json),
        Cmd::Volumes => volumes(cli.json),
    }
}

fn volumes(json: bool) -> ExitCode {
    let vols = match wrangle_io::volumes() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("cannot list volumes: {e}");
            return ExitCode::from(1);
        }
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

fn verify(path: &std::path::Path, json: bool) -> ExitCode {
    let tty = std::io::stderr().is_terminal() && !json;
    let mut n = 0usize;
    let res = wrangle_core::verify_folder(path, |p| {
        n += 1;
        if tty {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            eprint!("\r\x1b[K  {n} {name}");
        }
    });
    if tty {
        eprint!("\r\x1b[K");
    }
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "ok": false, "error": e.to_string() })
                );
            } else {
                eprintln!("cannot verify {}: {e}", path.display());
            }
            return ExitCode::from(1);
        }
    };
    if json {
        let v = serde_json::json!({
            "ok": report.is_ok(),
            "verified": report.verified.len(),
            "missing": report.missing,
            "new_files": report.new_files,
            "size_mismatches": report.size_mismatches.iter().map(|m| serde_json::json!({"path": m.path, "expected": m.expected, "actual": m.actual})).collect::<Vec<_>>(),
            "hash_mismatches": report.hash_mismatches.iter().map(|m| serde_json::json!({"path": m.path, "format": m.format, "expected": m.expected, "actual": m.actual})).collect::<Vec<_>>(),
            "unverifiable": report.unverifiable,
            "read_errors": report.read_errors.iter().map(|e| serde_json::json!({"path": e.path, "error": e.message})).collect::<Vec<_>>(),
            "chain_issues": report.chain_issues.iter().map(|c| format!("{}: {}", c.history, c.issue)).collect::<Vec<_>>(),
            "reference_issues": report.reference_issues.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>(),
            "report": report.to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&v).expect("json"));
    } else {
        println!("{report}");
        if report.is_ok() {
            println!(
                "\nOK: {} file(s) match the MHL history.",
                report.verified.len()
            );
        } else {
            println!("\nFAILED: the folder does not match its MHL history.");
        }
    }
    ExitCode::from(if report.is_ok() { 0 } else { 3 })
}

fn status(journal: &Journal, limit: usize, json: bool) -> ExitCode {
    let jobs = match journal.list_jobs(limit) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("cannot read journal: {e}");
            return ExitCode::from(1);
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&jobs).expect("json"));
        return ExitCode::SUCCESS;
    }
    if jobs.is_empty() {
        println!("no jobs yet");
    }
    for j in jobs {
        let reason = j.reason.map(|r| format!("  ({r})")).unwrap_or_default();
        println!("{}  {:<9}  {}{reason}", j.id, j.phase, j.source);
    }
    ExitCode::SUCCESS
}

pub(crate) fn human(bytes: f64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

static INTERRUPTS: AtomicU32 = AtomicU32::new(0);

pub(crate) fn run(
    json: bool,
    formats: &[Format],
    library: Option<&std::path::Path>,
    job: impl FnOnce(&RunOptions, &mut dyn FnMut(&Event)) -> Result<JobReport, JobError>,
) -> ExitCode {
    let opts = RunOptions::default();
    let control = opts.control.clone();
    let _ = ctrlc::set_handler(move || {
        if INTERRUPTS.fetch_add(1, Ordering::SeqCst) == 0 {
            eprintln!("\npausing at the next safe point… (Ctrl-C again to quit immediately)");
            control.pause();
        } else {
            // The journal is crash-safe: `wrangle resume` still works.
            std::process::exit(130);
        }
    });

    let tty = std::io::stderr().is_terminal() && !json;
    let mut stage_start = Instant::now();
    let mut on_event = |e: &Event| {
        let mut err = std::io::stderr();
        if json {
            return;
        }
        let clear = if tty { "\r\x1b[K" } else { "" };
        match e {
            Event::Job { job_id, resumed } => {
                let verb = if *resumed { "resuming" } else { "job" };
                let _ = writeln!(err, "{clear}{verb} {job_id}");
            }
            Event::Stage { stage } => {
                stage_start = Instant::now();
                if !matches!(stage, Stage::Done) {
                    let _ = writeln!(err, "{clear}{}", format!("{stage:?}").to_lowercase());
                } else {
                    let _ = write!(err, "{clear}");
                }
            }
            Event::Scanned {
                files,
                bytes,
                ignored,
            } => {
                let _ = writeln!(
                    err,
                    "  {files} files, {}, {ignored} OS junk ignored",
                    human(*bytes as f64)
                );
            }
            Event::Warning { warning } => {
                let _ = writeln!(err, "{clear}  WARNING: {}", warning);
            }
            Event::Progress {
                stage,
                done_bytes,
                total_bytes,
            } if tty => {
                let pct = if *total_bytes > 0 {
                    *done_bytes as f64 * 100.0 / *total_bytes as f64
                } else {
                    100.0
                };
                let secs = stage_start.elapsed().as_secs_f64().max(0.001);
                let _ = write!(
                    err,
                    "{clear}  {:?} {pct:5.1}%  {} / {}  {}/s",
                    stage,
                    human(*done_bytes as f64),
                    human(*total_bytes as f64),
                    human(*done_bytes as f64 / secs)
                );
            }
            Event::FileFailed {
                path,
                destination,
                reason,
            } => {
                let where_ = destination.map_or("source".to_string(), |d| format!("dest {d}"));
                let _ = writeln!(err, "{clear}  FAILED {path} [{where_}]: {reason}");
            }
            Event::Retry {
                path,
                destination,
                attempt,
                reason,
            } => {
                let where_ = destination.map_or("source".to_string(), |d| format!("dest {d}"));
                let _ = writeln!(err, "{clear}  retry #{attempt} {path} [{where_}]: {reason}");
            }
            Event::DestinationUnavailable {
                destination,
                reason,
            } => {
                let _ = writeln!(
                    err,
                    "{clear}  DESTINATION {destination} UNAVAILABLE: {reason}"
                );
            }
            Event::Paused { reason } => {
                let _ = writeln!(err, "{clear}  stopped: {reason}");
            }
            _ => {}
        }
    };

    let report = match job(&opts, &mut on_event) {
        Ok(r) => r,
        Err(JobError::Preflight(e)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "preflight_refused", "error": e.to_string() })
                );
            } else {
                eprintln!("\npreflight refused, nothing was written:\n  {e}");
            }
            return ExitCode::from(4);
        }
        Err(e) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "error", "error": e.to_string() })
                );
            } else {
                eprintln!("\n{e}");
            }
            return ExitCode::from(1);
        }
    };

    // Reports never fail the offload (plan §5.6); problems are shown.
    let written = if formats.is_empty() {
        Vec::new()
    } else {
        wrangle_report::write_all(&report, formats, library, &wrangle_report::Meta::current())
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("report serialises")
        );
    } else {
        print_summary(&report);
    }
    print_reports(&written, json);
    ExitCode::from(report.outcome.exit_code() as u8)
}

fn print_reports(written: &[wrangle_report::Written], json: bool) {
    let ok: Vec<_> = written.iter().filter(|w| w.error.is_none()).collect();
    let mut dirs: Vec<&std::path::Path> = ok.iter().filter_map(|w| w.path.parent()).collect();
    dirs.dedup();
    if !json && !dirs.is_empty() {
        println!("\nreports:");
        for d in dirs {
            println!("  {}", d.display());
        }
    }
    for w in written.iter().filter(|w| w.error.is_some()) {
        eprintln!(
            "  report not written: {}: {}",
            w.path.display(),
            w.error.as_deref().unwrap_or("")
        );
    }
}

pub(crate) fn print_summary(report: &JobReport) {
    let mut out = std::io::stdout();
    let secs = |d: std::time::Duration| d.as_secs_f64().max(0.001);
    let _ = writeln!(out);
    if !report.timings.copy.is_zero() {
        let _ = writeln!(
            out,
            "copy   {:.1}s  verify {:.1}s  (this run; cache bypass: {:?})",
            secs(report.timings.copy),
            report.timings.verify.as_secs_f64(),
            report.cache_bypass
        );
    }
    if report.algos.len() > 1 {
        let names: Vec<_> = report.algos.iter().map(|a| a.name()).collect();
        let _ = writeln!(
            out,
            "hashes: {} (verified with {})",
            names.join(", "),
            names[0]
        );
    }
    for (i, d) in report.destinations.iter().enumerate() {
        let state = match d.state {
            DestinationState::Active => String::new(),
            DestinationState::Lost => format!("  LOST ({})", d.reason.as_deref().unwrap_or("")),
            DestinationState::Full => format!("  FULL ({})", d.reason.as_deref().unwrap_or("")),
        };
        let _ = writeln!(
            out,
            "  dest {i}: {}  verified {}/{}  failed {}  flush {:?}{state}",
            d.root.display(),
            d.verified_files,
            report.files.len(),
            d.failed_files,
            d.sync_method
        );
        let present = report
            .files
            .iter()
            .filter(|f| f.destinations[i].already_present)
            .count();
        if present > 0 {
            let _ = writeln!(
                out,
                "          merged: {present} file(s) were already there and were re-read, not rewritten"
            );
        }
        if !d.mhl.is_empty() {
            let _ = writeln!(out, "          MHL: {}", d.mhl.join(", "));
        }
    }
    let src_bad = report
        .files
        .iter()
        .filter(|f| f.source_error.is_some())
        .count();
    if src_bad > 0 {
        let _ = writeln!(out, "  source problems: {src_bad} file(s)");
    }
    let pending = report
        .files
        .iter()
        .flat_map(|f| &f.destinations)
        .filter(|d| d.status == DestStatus::Pending)
        .count();
    if pending > 0 {
        let _ = writeln!(out, "  not copied yet: {pending} file-destination pair(s)");
    }
    let resume = format!("Resume with: wrangle resume {}", report.job_id);
    let verdict = match report.outcome {
        Outcome::Verified => format!(
            "VERIFIED: every file matches on all {} destination(s){}",
            report.destinations.len(),
            if report.mode == VerifyMode::SourceDest {
                " and on a second source read"
            } else {
                ""
            }
        ),
        Outcome::CopiedUnverified => {
            "COPIED, NOT VERIFIED (inline mode). Do not format the source.".into()
        }
        Outcome::Partial => {
            format!("PARTIAL: a destination dropped out. Do not format the source.\n{resume}")
        }
        Outcome::Paused => format!(
            "PAUSED: {}. Do not format the source.\n{resume}",
            report.reason.as_deref().unwrap_or("stopped")
        ),
        Outcome::Cancelled => "CANCELLED. Do not format the source.".into(),
        Outcome::Failed => "FAILED: see the errors above. Do not format the source.".into(),
    };
    let _ = writeln!(out, "\n{verdict}");
    let s = &report.safe_to_format;
    if s.safe {
        let _ = writeln!(
            out,
            "\nSAFE TO FORMAT: {} verified copies with MHL on separate physical drives.",
            s.counted_copies
        );
        if let Some(who) = &s.unknown_devices_sign_off {
            for c in &s.counted_on_sign_off {
                let _ = writeln!(
                    out,
                    "  - {c}: drive reports no identity; counted as separate on sign-off by {who}"
                );
            }
        }
    } else {
        let _ = writeln!(out, "\nNOT SAFE TO FORMAT:");
        for r in &s.reasons {
            let _ = writeln!(out, "  - {r}");
        }
    }
}
