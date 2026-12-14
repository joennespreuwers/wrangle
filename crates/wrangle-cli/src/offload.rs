//! `wrangle offload`: turn the command line (and an optional preset file)
//! into an API request, preview it (`--dry-run`) or run it.

use crate::{conn, follow};
use clap::Args;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use wrangle_api::client::{Client, ClientError};
use wrangle_api::endpoint::absolute;
use wrangle_api::{
    method, ExistingFolder, HashAlgo, OffloadRequest, Plan, PresetDest, PresetRef, ReportFormat,
    VerifyMode,
};
use wrangle_core::naming::Preset;

#[derive(Args)]
pub struct OffloadArgs {
    /// The card or folder to offload, e.g. /Volumes/A001.
    source: PathBuf,
    /// A destination folder. Repeat for more copies. Added to the preset's
    /// (presets can also name drives by volume label or UUID; see
    /// `wrangle volumes`).
    #[arg(short, long = "dest")]
    dest: Vec<PathBuf>,
    /// Name of the card folder on the destinations, e.g. A001 for a card
    /// that mounts as "Untitled". Also used as {reel} and {card_label}, and
    /// checked against the preset's card rules. Default: the source folder's
    /// name.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// A preset: a TOML file, or the name of one saved in the daemon's
    /// presets folder. Command-line options override it.
    #[arg(short, long)]
    preset: Option<String>,
    /// Folder template between each destination and the card, e.g.
    /// "{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}".
    #[arg(long)]
    path: Option<String>,
    /// A token value, e.g. --token production=NightShoot. Repeatable.
    #[arg(short, long = "token", value_name = "NAME=VALUE")]
    token: Vec<String>,
    /// The shoot day for {date} (YYYY-MM-DD). Default: today. Don't trust a
    /// laptop clock after midnight.
    #[arg(long)]
    date: Option<String>,
    /// Verification: source+dest (default), dest, or inline (no readback).
    #[arg(short, long)]
    mode: Option<VerifyMode>,
    /// Checksum algorithms, comma-separated: xxh64, xxh3, xxh128, md5,
    /// sha1, sha256, c4. The first is used for verification; all go into
    /// the MHL. Default: xxh64.
    #[arg(long = "hash", value_delimiter = ',')]
    hash: Option<Vec<HashAlgo>>,
    /// Verified copies on separate physical drives needed for SAFE TO
    /// FORMAT. Default: 2.
    #[arg(long)]
    copies: Option<u32>,
    /// Also write a legacy MHL 1.1 file next to the ASC MHL history.
    #[arg(long)]
    legacy_mhl: bool,
    /// When the card folder already exists on a destination: merge (copy
    /// into it; files already there are re-read and compared, never
    /// overwritten), suffix (use <card>_2), or fail. Default: merge.
    #[arg(long)]
    existing: Option<ExistingFolder>,
    /// Your initials: sign off that destinations whose drives report no
    /// identity (some USB bridges, RAID boxes) really are separate drives,
    /// so they count separately for SAFE TO FORMAT. Recorded in the report.
    #[arg(long, value_name = "INITIALS")]
    unknown_drives_are_separate: Option<String>,
    /// Report formats, comma-separated: txt, csv, json, or none. Written to
    /// `_reports/` next to the card on every destination and to the local
    /// library. Default: all three.
    #[arg(long = "report", value_delimiter = ',')]
    report: Option<Vec<String>>,
    /// Show the final paths, tokens and preflight result; write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Start the offload and return at once; follow it with
    /// `wrangle watch <job>`.
    #[arg(long)]
    detach: bool,
    /// I/O buffer size in MiB.
    #[arg(long, default_value_t = 8)]
    chunk_mib: u32,
}

/// The API request for these arguments. A preset that is a file is sent
/// inline; a bare name refers to one saved in the daemon.
pub fn request(a: &OffloadArgs) -> Result<OffloadRequest, String> {
    let preset = match &a.preset {
        None => None,
        Some(p) => {
            let path = PathBuf::from(p);
            let is_file = path.extension().is_some_and(|e| e == "toml")
                || p.contains(std::path::MAIN_SEPARATOR)
                || path.exists();
            if is_file {
                Some(PresetRef::Inline(Preset::load(&path)?))
            } else {
                Some(PresetRef::Name(p.clone()))
            }
        }
    };
    let mut tokens = BTreeMap::new();
    for t in &a.token {
        let (k, v) = t
            .split_once('=')
            .ok_or_else(|| format!("--token {t:?}: use NAME=VALUE"))?;
        tokens.insert(k.trim().to_string(), v.to_string());
    }
    let reports = match &a.report {
        None => None,
        Some(list) if list.iter().any(|f| f.eq_ignore_ascii_case("none")) => Some(Vec::new()),
        Some(list) => {
            let mut v = Vec::new();
            for f in list {
                let f = ReportFormat::from_str(f.trim())?;
                if !v.contains(&f) {
                    v.push(f);
                }
            }
            Some(v)
        }
    };
    Ok(OffloadRequest {
        source: absolute(&a.source),
        destinations: a
            .dest
            .iter()
            .map(|d| PresetDest::Path(absolute(d)))
            .collect(),
        card_name: a.name.clone(),
        preset,
        path: a.path.clone(),
        tokens,
        date: a.date.clone(),
        mode: a.mode,
        hash: a.hash.clone(),
        copies: a.copies,
        legacy_mhl: a.legacy_mhl,
        existing: a.existing,
        unknown_devices_sign_off: a.unknown_drives_are_separate.clone(),
        reports,
        chunk_mib: Some(a.chunk_mib),
    })
}

fn usage_error(e: &str, json: bool) -> ExitCode {
    if json {
        println!(
            "{}",
            serde_json::json!({ "outcome": "usage_error", "error": e })
        );
    } else {
        eprintln!("{e}");
    }
    ExitCode::from(1)
}

pub fn offload(c: &mut Client, a: OffloadArgs, json: bool) -> ExitCode {
    let req = match request(&a) {
        Ok(r) => r,
        Err(e) => return usage_error(&e, json),
    };
    if a.dry_run {
        return dry_run(c, &req, json);
    }
    follow::start(c, &req, a.detach, json)
}

fn dry_run(c: &mut Client, req: &OffloadRequest, json: bool) -> ExitCode {
    let p: Plan = match c.call(method::JOB_PLAN, req) {
        Ok(p) => p,
        Err(ClientError::Rpc(e)) if e.code == wrangle_api::code::BAD_REQUEST => {
            return usage_error(&e.message, json)
        }
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    if let Some(r) = &p.refusal {
        if !json {
            for n in &p.notes {
                eprintln!("  WARNING: {n}");
            }
        }
        if json {
            println!(
                "{}",
                serde_json::json!({ "outcome": "preflight_refused", "kind": r.kind, "error": r.message })
            );
        } else {
            eprintln!("preflight refused:\n  {}", r.message);
        }
        return ExitCode::from(4);
    }
    if json {
        let v = serde_json::json!({
            "outcome": "dry_run",
            "preview": {
                "source": p.source,
                "roots": p.roots,
                "files": p.files,
                "bytes": p.bytes,
                "algos": p.algos,
                "warnings": p.warnings,
            },
            "tokens": p.tokens,
            "notes": p.notes,
            "reports": p.reports,
        });
        println!("{}", serde_json::to_string_pretty(&v).expect("json"));
        return ExitCode::SUCCESS;
    }
    println!("DRY RUN: nothing was written.\n");
    println!("source:  {}", p.source.display());
    println!(
        "         {} files, {}",
        p.files,
        crate::human(p.bytes as f64)
    );
    println!("will create:");
    for r in &p.roots {
        println!("  {}", r.display());
    }
    let algos: Vec<&str> = p.algos.iter().map(|a| a.name()).collect();
    println!(
        "mode:    {}   hashes: {}   copies needed: {}",
        p.mode.as_str(),
        algos.join(", "),
        p.copies
    );
    if !p.tokens.is_empty() {
        println!("tokens:");
        for (k, v) in &p.tokens {
            println!("  {k:<12} {v}");
        }
    }
    for w in &p.warnings {
        println!("WARNING: {w}");
    }
    for n in &p.notes {
        println!("WARNING: {n}");
    }
    println!("\npreflight passed.");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::path::Path;

    #[derive(Parser)]
    struct T {
        #[command(flatten)]
        a: OffloadArgs,
    }

    #[test]
    fn flags_become_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let preset = dir.path().join("p.toml");
        std::fs::write(&preset, "name = \"Feature\"\n").unwrap();
        let t = T::parse_from([
            "x",
            "A003",
            "-d",
            "/Volumes/SHUTTLE",
            "--preset",
            preset.to_str().unwrap(),
            "--token",
            "shootday=3",
            "--report",
            "csv,txt,csv",
            "--copies",
            "3",
        ]);
        let r = request(&t.a).unwrap();
        assert!(r.source.is_absolute() && r.source.ends_with("A003"));
        assert_eq!(
            r.destinations,
            vec![PresetDest::Path(absolute(Path::new("/Volumes/SHUTTLE")))]
        );
        assert!(
            matches!(r.preset, Some(PresetRef::Inline(ref p)) if p.name.as_deref() == Some("Feature"))
        );
        assert_eq!(r.tokens["shootday"], "3");
        assert_eq!(r.reports, Some(vec![ReportFormat::Csv, ReportFormat::Txt]));
        assert_eq!(r.copies, Some(3));

        let t = T::parse_from(["x", "/A", "--preset", "Feature Day", "--report", "none"]);
        let r = request(&t.a).unwrap();
        assert!(matches!(r.preset, Some(PresetRef::Name(ref n)) if n == "Feature Day"));
        assert_eq!(r.reports, Some(vec![]));
    }

    #[test]
    fn bad_flags_are_usage_errors() {
        let t = T::parse_from(["x", "/A", "--token", "oops"]);
        assert!(request(&t.a).unwrap_err().contains("NAME=VALUE"));
        let t = T::parse_from(["x", "/A", "--report", "pdf"]);
        assert!(request(&t.a).unwrap_err().contains("Phase 2"));
    }
}
