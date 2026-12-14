//! Human output: the end-of-job summary and report locations (unchanged
//! from the in-process CLI, now fed by the daemon's `job.get`).

use std::io::Write;
use wrangle_api::{DestStatus, DestinationState, JobReport, Outcome, VerifyMode};

pub fn human(bytes: f64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

/// How copies were read back past the cache, in the OS's own terms.
pub fn bypass_text(b: &[wrangle_api::CacheBypass]) -> String {
    use wrangle_api::CacheBypass as C;
    let mut names: Vec<&str> = b
        .iter()
        .map(|x| match x {
            C::NoCache => "F_NOCACHE",
            C::DirectIo => "O_DIRECT",
            C::FadviseFallback => "posix_fadvise, weaker",
            C::NoBuffering => "FILE_FLAG_NO_BUFFERING",
        })
        .collect();
    names.dedup();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// How a destination's files were flushed to the drive.
pub fn sync_text(s: Option<wrangle_api::SyncMethod>) -> &'static str {
    match s {
        Some(wrangle_api::SyncMethod::FullFsync) => "F_FULLFSYNC",
        Some(wrangle_api::SyncMethod::Fsync) => "fsync",
        Some(wrangle_api::SyncMethod::FlushFileBuffers) => "FlushFileBuffers",
        None => "not flushed",
    }
}

pub fn print_reports(written: &[wrangle_api::ReportWritten], json: bool) {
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

pub fn print_summary(report: &JobReport) {
    let mut out = std::io::stdout();
    let secs = |d: std::time::Duration| d.as_secs_f64().max(0.001);
    let _ = writeln!(out);
    if !report.timings.copy.is_zero() {
        let _ = writeln!(
            out,
            "copy   {:.1}s  verify {:.1}s  (this run; read back with {})",
            secs(report.timings.copy),
            report.timings.verify.as_secs_f64(),
            bypass_text(&report.cache_bypass)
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
        let flush = match d.sync_method {
            Some(wrangle_api::SyncMethod::FullFsync) => "  flushed to the drive (F_FULLFSYNC)",
            Some(wrangle_api::SyncMethod::Fsync) => "  flushed (fsync)",
            Some(wrangle_api::SyncMethod::FlushFileBuffers) => "  flushed (FlushFileBuffers)",
            None => "",
        };
        let _ = writeln!(
            out,
            "  destination {}: {}  verified {}/{}  failed {}{flush}{state}",
            i + 1,
            d.root.display(),
            d.verified_files,
            report.files.len(),
            d.failed_files,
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
