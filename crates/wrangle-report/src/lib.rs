//! Offload reports: TXT (for people), CSV (for spreadsheets) and JSON (for
//! scripts), plan §1.4 and §5.6.
//!
//! * Problems come first: the verdict, SAFE TO FORMAT or the reasons it is
//!   not, then every failure and warning, then the details.
//! * Every report states the Wrangle version, OS, machine, user, hash
//!   algorithms, verification mode, cache-bypass and flush methods, and
//!   times in local time with the UTC offset.
//! * Reports go to `_reports/` next to the card folder on every reachable
//!   destination (outside the card folder, so its MHL stays clean) and to
//!   the local library. Writing a report never fails the offload: every
//!   target's result is returned for the caller to show.

use chrono::{DateTime, Local};
use serde::Serialize;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use wrangle_core::{DestStatus, DestinationState, JobReport, Outcome, VerifyMode};

/// The machine a report was made on.
#[derive(Debug, Clone, Serialize)]
pub struct Meta {
    pub hostname: String,
    pub user: String,
    /// e.g. `macos 15.5 (aarch64)`.
    pub os: String,
    /// When the report was written, local time with UTC offset.
    pub written: String,
}

impl Meta {
    pub fn current() -> Meta {
        Meta {
            hostname: gethostname::gethostname().to_string_lossy().into_owned(),
            user: std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_else(|_| "unknown".into()),
            os: os_description(),
            written: local_time(chrono::Utc::now().timestamp()),
        }
    }
}

fn os_description() -> String {
    let version = os_version().map(|v| format!(" {v}")).unwrap_or_default();
    format!(
        "{}{version} ({})",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn os_version() -> Option<String> {
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    } else if cfg!(target_os = "linux") {
        let text = std::fs::read_to_string("/etc/os-release").ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
    } else {
        None
    }
}

/// `2026-12-03 14:17:16 +01:00`.
pub fn local_time(unix: i64) -> String {
    DateTime::from_timestamp(unix, 0)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| unix.to_string())
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[schemars(rename = "ReportFormat")]
pub enum Format {
    Txt,
    Csv,
    Json,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Txt, Format::Csv, Format::Json];

    pub fn ext(self) -> &'static str {
        match self {
            Format::Txt => "txt",
            Format::Csv => "csv",
            Format::Json => "json",
        }
    }

    pub fn render(self, r: &JobReport, m: &Meta) -> String {
        match self {
            Format::Txt => txt(r, m),
            Format::Csv => csv(r),
            Format::Json => json(r, m),
        }
    }
}

impl std::str::FromStr for Format {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "txt" | "text" => Ok(Format::Txt),
            "csv" => Ok(Format::Csv),
            "json" => Ok(Format::Json),
            "pdf" | "html" => Err(format!(
                "{s} reports are not available yet (Phase 2); use txt, csv or json"
            )),
            _ => Err(format!("unknown report format '{s}' (txt, csv, json)")),
        }
    }
}

fn outcome_line(r: &JobReport) -> String {
    match r.outcome {
        Outcome::Verified => {
            let src = if r.mode == VerifyMode::SourceDest {
                " and on a second source read"
            } else {
                ""
            };
            format!(
                "VERIFIED: every file matches on all {} destination(s){src}",
                r.destinations.len()
            )
        }
        Outcome::CopiedUnverified => "COPIED, NOT VERIFIED (inline mode)".into(),
        Outcome::Partial => "PARTIAL: a destination dropped out; resume to finish".into(),
        Outcome::Paused => format!(
            "PAUSED: {}; resume to finish",
            r.reason.as_deref().unwrap_or("stopped")
        ),
        Outcome::Cancelled => "CANCELLED".into(),
        Outcome::Failed => "FAILED: see the problems below".into(),
    }
}

fn card_name(r: &JobReport) -> String {
    if let Some(n) = &r.card_name {
        return n.clone();
    }
    r.source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".into())
}

fn status_word(s: &DestStatus) -> &'static str {
    match s {
        DestStatus::Pending => "pending",
        DestStatus::Copied => "copied",
        DestStatus::Verified => "verified",
        DestStatus::Failed(_) => "FAILED",
    }
}

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.2} {}", U[i])
    }
}

/// Problems, most severe first: (kind, text).
fn problems(r: &JobReport) -> Vec<(&'static str, String)> {
    let mut v = Vec::new();
    for f in &r.files {
        if let Some(e) = &f.source_error {
            v.push(("SOURCE", format!("{}: {e}", f.path)));
        }
    }
    for f in &r.files {
        for (d, x) in f.destinations.iter().enumerate() {
            if let DestStatus::Failed(e) = &x.status {
                v.push(("FAILED", format!("{} [destination {}]: {e}", f.path, d + 1)));
            }
        }
    }
    for (d, x) in r.destinations.iter().enumerate() {
        if x.state != DestinationState::Active {
            v.push((
                "DEST",
                format!(
                    "destination {} {}: {}",
                    d + 1,
                    x.root.display(),
                    x.reason.as_deref().unwrap_or("unavailable")
                ),
            ));
        }
    }
    let pending = r
        .files
        .iter()
        .flat_map(|f| &f.destinations)
        .filter(|d| d.status == DestStatus::Pending)
        .count();
    if pending > 0 {
        v.push((
            "PENDING",
            format!("{pending} file copy/copies not written yet"),
        ));
    }
    for w in &r.warnings {
        v.push(("WARNING", w.to_string()));
    }
    v
}

pub fn txt(r: &JobReport, m: &Meta) -> String {
    let mut o = String::new();
    let card = card_name(r);
    let _ = writeln!(o, "WRANGLE OFFLOAD REPORT: {card}");
    let _ = writeln!(o, "{}", "=".repeat(24 + card.chars().count()));
    let _ = writeln!(o);
    let _ = writeln!(o, "Result:  {}", outcome_line(r));
    let s = &r.safe_to_format;
    if s.safe {
        let _ = writeln!(
            o,
            "Card:    SAFE TO FORMAT ({} verified copies with MHL on separate physical drives)",
            s.counted_copies
        );
        if let Some(who) = &s.unknown_devices_sign_off {
            for c in &s.counted_on_sign_off {
                let _ = writeln!(
                    o,
                    "           - {c}: the drive reports no identity; counted as a separate \
                     drive on sign-off by {who}"
                );
            }
        }
    } else {
        let _ = writeln!(o, "Card:    NOT SAFE TO FORMAT");
        for reason in &s.reasons {
            let _ = writeln!(o, "           - {reason}");
        }
    }

    let probs = problems(r);
    let _ = writeln!(o);
    if probs.is_empty() {
        let _ = writeln!(o, "PROBLEMS: none");
    } else {
        let _ = writeln!(o, "PROBLEMS ({})", probs.len());
        for (k, t) in &probs {
            let _ = writeln!(o, "  {k:<8} {t}");
        }
    }

    let _ = writeln!(o);
    let _ = writeln!(o, "JOB");
    let algos: Vec<&str> = r.algos.iter().map(|a| a.name()).collect();
    let kv = |o: &mut String, k: &str, v: &str| {
        let _ = writeln!(o, "  {k:<15} {v}");
    };
    kv(&mut o, "Job id", &r.job_id);
    kv(&mut o, "Source", &r.source.display().to_string());
    if !r.selection.is_empty() {
        kv(&mut o, "Selection", &r.selection.join(", "));
    }
    kv(&mut o, "Created", &local_time(r.created_unix));
    kv(&mut o, "Finished", &local_time(r.finished_unix));
    kv(&mut o, "Report written", &m.written);
    kv(&mut o, "Wrangle", &r.wrangle_version);
    kv(&mut o, "Machine", &m.hostname);
    kv(&mut o, "User", &m.user);
    kv(&mut o, "OS", &m.os);
    kv(&mut o, "Verification", r.mode.as_str());
    kv(
        &mut o,
        "Hashes",
        &format!("{} (verified with {})", algos.join(", "), algos[0]),
    );
    kv(
        &mut o,
        "Cache bypass",
        &if r.cache_bypass.is_empty() {
            "none used in this run".to_string()
        } else {
            format!("{:?}", r.cache_bypass)
        },
    );
    kv(
        &mut o,
        "Files",
        &format!("{} ({})", r.files.len(), human(r.total_bytes)),
    );
    if !r.source_histories.is_empty() {
        kv(
            &mut o,
            "Card MHL",
            &format!(
                "checked against history in {}",
                r.source_histories.join(", ")
            ),
        );
    }
    for (k, v) in &r.tokens {
        kv(&mut o, k, v);
    }
    if !r.ignored.is_empty() {
        kv(
            &mut o,
            "OS junk skipped",
            &format!("{} ({})", r.ignored.len(), r.ignored.join(", ")),
        );
    }
    if !r.symlinks.is_empty() {
        kv(
            &mut o,
            "Symlinks skipped",
            &format!("{} ({})", r.symlinks.len(), r.symlinks.join(", ")),
        );
    }

    let _ = writeln!(o);
    let _ = writeln!(o, "DESTINATIONS");
    for (d, x) in r.destinations.iter().enumerate() {
        let _ = writeln!(o, "  [{d}] {}", x.root.display());
        let state = match x.state {
            DestinationState::Active => "connected".to_string(),
            DestinationState::Lost => format!("LOST ({})", x.reason.as_deref().unwrap_or("")),
            DestinationState::Full => format!("FULL ({})", x.reason.as_deref().unwrap_or("")),
        };
        let _ = writeln!(
            o,
            "      {state}; verified {}/{}, failed {}, {} written; flush {}",
            x.verified_files,
            r.files.len(),
            x.failed_files,
            human(x.bytes_written),
            x.sync_method
                .map(|m| format!("{m:?}"))
                .unwrap_or_else(|| "-".into())
        );
        if !x.devices.is_empty() {
            let devs: Vec<String> = x.devices.iter().map(device).collect();
            let _ = writeln!(o, "      drive: {}", devs.join(" + "));
        }
        let present = r
            .files
            .iter()
            .filter(|f| f.destinations.get(d).is_some_and(|d| d.already_present))
            .count();
        if present > 0 {
            let _ = writeln!(
                o,
                "      merged into an existing folder: {present} file(s) were already there, \
                 re-read and compared, not rewritten"
            );
        }
        if !x.mhl.is_empty() {
            let _ = writeln!(o, "      MHL: {}", x.mhl.join(", "));
        }
    }

    let _ = writeln!(o);
    let _ = writeln!(o, "FILES");
    let cols: Vec<String> = (0..r.destinations.len())
        .map(|d| format!("[{d}]"))
        .collect();
    let _ = writeln!(
        o,
        "  {:<9} {:>14}  {:<w$}  path",
        cols.join(" "),
        "size",
        algos[0],
        w = hex_width(r)
    );
    for f in &r.files {
        let st: Vec<String> = f
            .destinations
            .iter()
            .map(|d| short(&d.status).to_string())
            .collect();
        let hash = f
            .source_hash
            .as_ref()
            .map(|h| h.to_mhl_string())
            .unwrap_or_else(|| "-".into());
        let src = if f.source_error.is_some() { " (!)" } else { "" };
        let _ = writeln!(
            o,
            "  {:<9} {:>14}  {:<w$}  {}{src}",
            st.join(" "),
            f.size,
            hash,
            f.path,
            w = hex_width(r)
        );
        for h in &f.other_hashes {
            let _ = writeln!(
                o,
                "  {:<9} {:>14}  {}:{}",
                "",
                "",
                h.algo.name(),
                h.to_mhl_string()
            );
        }
    }
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "  V verified (uncached readback matched)  C copied, not read back  P pending  F FAILED"
    );
    if r.mode == VerifyMode::SourceDest {
        let _ = writeln!(
            o,
            "  Source re-read independently (uncached) for every file; (!) marks source problems."
        );
    }
    o
}

fn hex_width(r: &JobReport) -> usize {
    r.algos
        .first()
        .map(|a| match a {
            wrangle_hash::HashAlgo::C4 => 90,
            a => a.digest_len() * 2,
        })
        .unwrap_or(16)
}

fn short(s: &DestStatus) -> &'static str {
    match s {
        DestStatus::Pending => "P",
        DestStatus::Copied => "C",
        DestStatus::Verified => "V",
        DestStatus::Failed(_) => "F",
    }
}

fn device(d: &wrangle_io::PhysicalDevice) -> String {
    match d {
        wrangle_io::PhysicalDevice::Disk {
            id,
            bsd_or_kernel_name,
            ..
        } => format!("{bsd_or_kernel_name} {id}"),
        wrangle_io::PhysicalDevice::Network { server, share } => format!("//{server}/{share}"),
        wrangle_io::PhysicalDevice::Unknown { hint } => format!("unknown ({hint})"),
        wrangle_io::PhysicalDevice::VirtualDisk { hint } => format!("virtual ({hint})"),
    }
}

fn csv_field(s: &str) -> String {
    // A file named `=HYPERLINK(…)` must not become a formula when the CSV is
    // opened in a spreadsheet: a leading `'` keeps it text.
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        return csv_field_plain(&format!("'{s}"));
    }
    csv_field_plain(s)
}

fn csv_field_plain(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// One row per file: hashes, source re-read, and each destination's status.
pub fn csv(r: &JobReport) -> String {
    let mut o = String::new();
    let mut head: Vec<String> = vec!["path".into(), "size_bytes".into()];
    head.extend(r.algos.iter().map(|a| a.name().to_string()));
    head.push("source_reread".into());
    head.push("source_error".into());
    for d in 0..r.destinations.len() {
        head.push(format!("dest{d}_status"));
        head.push(format!("dest{d}_error"));
    }
    let _ = writeln!(o, "{}", head.join(","));
    for f in &r.files {
        let mut row = vec![csv_field(&f.path), f.size.to_string()];
        for a in &r.algos {
            let h = f
                .source_hash
                .iter()
                .chain(&f.other_hashes)
                .find(|h| h.algo == *a)
                .map(|h| h.to_mhl_string())
                .unwrap_or_default();
            row.push(h);
        }
        row.push(match (&f.source_verify_hash, &f.source_hash) {
            (Some(v), Some(h)) if v == h => "match".into(),
            (Some(_), Some(_)) => "MISMATCH".into(),
            _ => String::new(),
        });
        row.push(csv_field(f.source_error.as_deref().unwrap_or("")));
        for d in &f.destinations {
            row.push(status_word(&d.status).into());
            row.push(match &d.status {
                DestStatus::Failed(e) => csv_field(e),
                _ => String::new(),
            });
        }
        let _ = writeln!(o, "{}", row.join(","));
    }
    o
}

#[derive(Serialize)]
struct JsonReport<'a> {
    report_format: u32,
    meta: &'a Meta,
    created_local: String,
    finished_local: String,
    #[serde(flatten)]
    job: &'a JobReport,
}

/// The full job report plus machine info; stable for scripts.
pub fn json(r: &JobReport, m: &Meta) -> String {
    serde_json::to_string_pretty(&JsonReport {
        report_format: 1,
        meta: m,
        created_local: local_time(r.created_unix),
        finished_local: local_time(r.finished_unix),
        job: r,
    })
    .expect("report serialises")
}

/// Where a report went, or why it could not be written.
#[derive(Debug, Clone, Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ReportWritten")]
pub struct Written {
    pub path: PathBuf,
    pub error: Option<String>,
}

/// `<card>_<job id>_<finish time>` (local time, no separators that any
/// filesystem rejects).
pub fn file_stem(r: &JobReport) -> String {
    let when = DateTime::from_timestamp(r.finished_unix, 0)
        .map(|t| t.with_timezone(&Local).format("%Y%m%d-%H%M%S").to_string())
        .unwrap_or_default();
    format!("{}_{}_{when}", card_name(r), r.job_id)
}

/// Folders reports go to: `_reports/` next to the card folder on every
/// connected destination, and `library` (if given).
pub fn targets(r: &JobReport, library: Option<&Path>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = r
        .destinations
        .iter()
        .filter(|d| d.state == DestinationState::Active && d.root.is_dir())
        .filter_map(|d| d.root.parent().map(|p| p.join("_reports")))
        .collect();
    if let Some(l) = library {
        v.push(l.to_path_buf());
    }
    v.dedup();
    v
}

/// Writes every format to every target. Never panics or stops early: each
/// file's outcome is in the result.
pub fn write_all(
    r: &JobReport,
    formats: &[Format],
    library: Option<&Path>,
    meta: &Meta,
) -> Vec<Written> {
    let stem = file_stem(r);
    let rendered: Vec<(Format, String)> = formats.iter().map(|f| (*f, f.render(r, meta))).collect();
    let mut out = Vec::new();
    for dir in targets(r, library) {
        for (f, text) in &rendered {
            let path = dir.join(format!("{stem}.{}", f.ext()));
            let error = write_file(&dir, &path, text.as_bytes()).err();
            out.push(Written {
                path,
                error: error.map(|e| e.to_string()),
            });
        }
        move_earlier_runs(&dir, &r.job_id, &stem);
    }
    out
}

/// A resumed job writes new reports: the ones of its earlier runs (often
/// PARTIAL) move to `earlier/`, so the folder shows one verdict per job.
fn move_earlier_runs(dir: &Path, job_id: &str, stem: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let tag = format!("_{job_id}_");
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str() else { continue };
        let ours = Format::ALL
            .iter()
            .any(|f| n.ends_with(&format!(".{}", f.ext())));
        if ours && n.contains(&tag) && !n.starts_with(&format!("{stem}.")) {
            let earlier = dir.join("earlier");
            if std::fs::create_dir_all(&earlier).is_ok() {
                let _ = std::fs::rename(e.path(), earlier.join(&name));
            }
        }
    }
}

/// Temp file, flush, rename: a report is either complete or absent.
fn write_file(dir: &Path, path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp-wrangle");
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_keeps_formulas_as_text() {
        assert_eq!(csv_field("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_field("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_field("CLIPS/A001.MOV"), "CLIPS/A001.MOV");
    }

    #[test]
    fn csv_quotes_fields() {
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("plain"), "plain");
    }

    #[test]
    fn local_time_has_offset() {
        let t = local_time(0);
        assert!(
            t.contains(':') && (t.contains('+') || t.contains('-')),
            "{t}"
        );
    }

    #[test]
    fn formats_parse() {
        assert_eq!("TXT".parse::<Format>().unwrap(), Format::Txt);
        assert!("pdf".parse::<Format>().unwrap_err().contains("Phase 2"));
    }
}
