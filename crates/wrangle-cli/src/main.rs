//! `wrangle`: verified multi-destination offloads.

use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
use wrangle_core::journal::Journal;
use wrangle_core::{
    DestStatus, DestinationState, Event, JobError, JobReport, JobSpec, Outcome, RunOptions, Stage,
    VerifyMode, Warning,
};
use wrangle_hash::HashAlgo;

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
    /// The source is copied into `<dest>/<source folder name>/` on every
    /// destination. Press Ctrl-C once to pause (resumable), twice to quit.
    Offload {
        /// The card or folder to offload, e.g. /Volumes/A001.
        source: PathBuf,
        /// A destination parent folder. Repeat for more copies.
        #[arg(short, long = "dest", required = true)]
        dest: Vec<PathBuf>,
        /// Verification: source+dest (default), dest, or inline (no readback).
        #[arg(short, long, default_value = "source+dest")]
        mode: VerifyMode,
        /// Checksum algorithms, comma-separated: xxh64, xxh3, xxh128, md5,
        /// sha1, sha256, c4. The first is used for verification; all go
        /// into the MHL.
        #[arg(long = "hash", default_value = "xxh64", value_delimiter = ',')]
        hash: Vec<HashAlgo>,
        /// Verified copies on separate physical drives needed for SAFE TO FORMAT.
        #[arg(long, default_value_t = 2)]
        copies: usize,
        /// Also write a legacy MHL 1.1 file next to the ASC MHL history.
        #[arg(long)]
        legacy_mhl: bool,
        /// I/O buffer size in MiB.
        #[arg(long, default_value_t = 8)]
        chunk_mib: usize,
    },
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
    let mut journal = match Journal::open(&journal_path) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("cannot open journal {}: {e}", journal_path.display());
            return ExitCode::from(1);
        }
    };

    match cli.cmd {
        Cmd::Offload {
            source,
            dest,
            mode,
            hash,
            copies,
            legacy_mhl,
            chunk_mib,
        } => {
            let mut spec = JobSpec::new(source, dest);
            spec.mode = mode;
            spec.algos = hash;
            spec.min_copies = copies.max(1);
            spec.legacy_mhl = legacy_mhl;
            spec.chunk_size = chunk_mib.clamp(1, 256) << 20;
            run(cli.json, |opts, on_event| {
                wrangle_core::start(&spec, &mut journal, opts, on_event)
            })
        }
        Cmd::Resume { job_id } => run(cli.json, |opts, on_event| {
            wrangle_core::resume(&job_id, &mut journal, opts, on_event)
        }),
        Cmd::Status { limit } => status(&journal, limit, cli.json),
        Cmd::Verify { path } => verify(&path, cli.json),
    }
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

fn describe(w: &Warning) -> String {
    let list = |v: &[PathBuf]| {
        v.iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match w {
        Warning::SameDevice { destinations } => format!(
            "these destinations are on ONE physical drive and count as one copy: {}",
            list(destinations)
        ),
        Warning::DestinationOnSourceDevice { destination } => format!(
            "{} is on the same physical device as the source: it is not a backup",
            destination.display()
        ),
        Warning::UnknownDevice { path, reason } => format!(
            "cannot identify the physical drive of {} ({reason}); it counts as the same drive as \
             any other unknown one",
            path.display()
        ),
        Warning::SymlinksSkipped { count } => {
            format!("{count} symlink(s) on the source are not followed or copied")
        }
        Warning::ZeroByteFiles { count } => {
            format!("{count} zero-byte file(s) on the source: often a camera fault, check them")
        }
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
    }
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

fn human(bytes: f64) -> String {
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

fn run(
    json: bool,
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
                let _ = writeln!(err, "{clear}  WARNING: {}", describe(warning));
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

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("report serialises")
        );
    } else {
        print_summary(&report);
    }
    ExitCode::from(report.outcome.exit_code() as u8)
}

fn print_summary(report: &JobReport) {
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
    } else {
        let _ = writeln!(out, "\nNOT SAFE TO FORMAT:");
        for r in &s.reasons {
            let _ = writeln!(out, "  - {r}");
        }
    }
}
