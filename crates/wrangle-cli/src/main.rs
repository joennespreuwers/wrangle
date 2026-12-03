//! `wrangle`: verified multi-destination offloads.

use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use wrangle_core::{DestStatus, Event, JobSpec, Outcome, Stage, VerifyMode};
use wrangle_hash::HashAlgo;

#[derive(Parser)]
#[command(
    name = "wrangle",
    version,
    about = "Verified multi-destination media offloads"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Copy a card (or any folder) to one or more destinations and verify.
    ///
    /// The source is copied into `<dest>/<source folder name>/` on every
    /// destination. Exit codes: 0 all verified, 1 usage/internal error,
    /// 3 failed, 4 preflight refused (nothing written).
    Offload {
        /// The card or folder to offload, e.g. /Volumes/A001.
        source: PathBuf,
        /// A destination parent folder. Repeat for more copies.
        #[arg(short, long = "dest", required = true)]
        dest: Vec<PathBuf>,
        /// Verification: source+dest (default), dest, or inline (no readback).
        #[arg(short, long, default_value = "source+dest")]
        mode: VerifyMode,
        /// Checksum algorithm.
        #[arg(long = "hash", default_value = "xxh64")]
        hash: HashAlgo,
        /// I/O buffer size in MiB.
        #[arg(long, default_value_t = 8)]
        chunk_mib: usize,
        /// Print the full job report as JSON on stdout instead of a summary.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Offload {
            source,
            dest,
            mode,
            hash,
            chunk_mib,
            json,
        } => {
            let mut spec = JobSpec::new(source, dest);
            spec.mode = mode;
            spec.algo = hash;
            spec.chunk_size = chunk_mib.clamp(1, 256) << 20;
            offload(&spec, json)
        }
    }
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

fn offload(spec: &JobSpec, json: bool) -> ExitCode {
    let tty = std::io::stderr().is_terminal() && !json;
    let started = std::time::Instant::now();
    let mut stage_start = started;
    let mut on_event = |e: &Event| {
        let mut err = std::io::stderr();
        match e {
            Event::Stage { stage } => {
                stage_start = std::time::Instant::now();
                if tty {
                    let _ = write!(err, "\r\x1b[K");
                }
                if !json && !matches!(stage, Stage::Done) {
                    let _ = writeln!(err, "{}", format!("{stage:?}").to_lowercase());
                }
            }
            Event::Scanned {
                files,
                bytes,
                ignored,
            } if !json => {
                let _ = writeln!(
                    err,
                    "  {files} files, {}, {ignored} OS junk ignored",
                    human(*bytes as f64)
                );
            }
            Event::Warning { warning } if !json => {
                let _ = writeln!(
                    err,
                    "  WARNING: {}",
                    serde_json::to_string(warning).unwrap_or_default()
                );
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
                    "\r\x1b[K  {:?} {pct:5.1}%  {} / {}  {}/s",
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
            } if !json => {
                if tty {
                    let _ = write!(err, "\r\x1b[K");
                }
                let where_ = destination.map_or("source".to_string(), |d| format!("dest {d}"));
                let _ = writeln!(err, "  FAILED {path} [{where_}]: {reason}");
            }
            _ => {}
        }
    };

    let report = match wrangle_core::run(spec, &mut on_event) {
        Ok(r) => r,
        Err(e) => {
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
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("report serialises")
        );
        return ExitCode::from(report.outcome.exit_code() as u8);
    }

    let mut out = std::io::stdout();
    let _ = writeln!(out);
    let secs = |d: std::time::Duration| d.as_secs_f64().max(0.001);
    let _ = writeln!(
        out,
        "copy   {} in {:.1}s ({}/s, read once, written to {} destination(s))",
        human(report.total_bytes as f64),
        secs(report.timings.copy),
        human(report.total_bytes as f64 / secs(report.timings.copy)),
        report.destinations.len()
    );
    if report.mode != VerifyMode::Inline {
        let _ = writeln!(
            out,
            "verify {:.1}s  (cache bypass: {:?})",
            secs(report.timings.verify),
            report.cache_bypass
        );
    }
    for (i, d) in report.destinations.iter().enumerate() {
        let _ = writeln!(
            out,
            "  dest {i}: {}  verified {}/{}  failed {}  flush {:?}",
            d.root.display(),
            d.verified_files,
            report.files.len(),
            d.failed_files,
            d.sync_method
        );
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
        let _ = writeln!(out, "  not copied: {pending} file-destination pair(s)");
    }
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
        Outcome::Failed => "FAILED: see the errors above. Do not format the source.".into(),
    };
    let _ = writeln!(out, "\n{verdict}");
    let _ = writeln!(
        out,
        "(Phase 0 build: no SAFE TO FORMAT status yet. It needs the physical-device and MHL checks.)"
    );
    ExitCode::from(report.outcome.exit_code() as u8)
}
