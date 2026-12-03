//! `wrangle offload`: build the job from the command line and an optional
//! preset, preview it (`--dry-run`), run it, write reports.

use crate::run;
use clap::Args;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use wrangle_core::journal::Journal;
use wrangle_core::naming::{self, Preset, Tokens};
use wrangle_core::{JobError, JobSpec, RunOptions, VerifyMode};
use wrangle_hash::HashAlgo;
use wrangle_report::Format;

#[derive(Args)]
pub struct OffloadArgs {
    /// The card or folder to offload, e.g. /Volumes/A001.
    source: PathBuf,
    /// A destination folder. Repeat for more copies. Added to the preset's.
    #[arg(short, long = "dest")]
    dest: Vec<PathBuf>,
    /// A preset file (TOML): destinations, folder template, tokens, hashes,
    /// mode, reports. Command-line options override it.
    #[arg(short, long)]
    preset: Option<PathBuf>,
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
    copies: Option<usize>,
    /// Also write a legacy MHL 1.1 file next to the ASC MHL history.
    #[arg(long)]
    legacy_mhl: bool,
    /// Report formats, comma-separated: txt, csv, json, or none. Written to
    /// `_reports/` next to the card on every destination and to the local
    /// library. Default: all three.
    #[arg(long = "report", value_delimiter = ',')]
    report: Option<Vec<String>>,
    /// Show the final paths, tokens and preflight result; write nothing.
    #[arg(long)]
    dry_run: bool,
    /// I/O buffer size in MiB.
    #[arg(long, default_value_t = 8)]
    chunk_mib: usize,
}

#[derive(Debug)]
pub struct Built {
    pub spec: JobSpec,
    pub formats: Vec<Format>,
    pub notes: Vec<String>,
}

fn parse_formats(list: &[String]) -> Result<Vec<Format>, String> {
    if list.iter().any(|f| f.eq_ignore_ascii_case("none")) {
        return Ok(Vec::new());
    }
    let mut v = Vec::new();
    for f in list {
        let f = Format::from_str(f.trim())?;
        if !v.contains(&f) {
            v.push(f);
        }
    }
    Ok(v)
}

/// Merges preset and command line into a job.
pub fn build(a: &OffloadArgs) -> Result<Built, String> {
    let preset = match &a.preset {
        Some(p) => Preset::load(p)?,
        None => Preset::default(),
    };
    let mut notes = Vec::new();
    let mut dests = preset.destinations.clone();
    for d in &a.dest {
        if !dests.contains(d) {
            dests.push(d.clone());
        }
    }
    if dests.is_empty() {
        return Err(
            "no destination: give --dest (repeatable) or a preset with destinations".into(),
        );
    }

    let mut custom: BTreeMap<String, String> = preset.tokens.clone();
    for t in &a.token {
        let (k, v) = t
            .split_once('=')
            .ok_or_else(|| format!("--token {t:?}: use NAME=VALUE"))?;
        custom.insert(k.trim().to_string(), v.to_string());
    }
    let date = match &a.date {
        Some(d) => naming::parse_date(d)?,
        None => naming::today(),
    };
    let label = a
        .source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let camera = preset.camera_for(&label);
    if let Some(w) = preset.check_card_label(&label) {
        notes.push(w);
    }
    let tokens = Tokens::for_card(&a.source, date, camera, &custom);
    let template = a.path.clone().or(preset.path.clone());
    let subfolder = match &template {
        Some(t) => tokens.expand(t)?,
        None => PathBuf::new(),
    };

    let mut spec = JobSpec::new(&a.source, dests);
    spec.subfolder = subfolder;
    if let Some(m) = a.mode {
        spec.mode = m;
    } else if let Some(m) = &preset.mode {
        spec.mode = VerifyMode::from_str(m).map_err(|e| format!("preset mode: {e}"))?;
    }
    if let Some(h) = &a.hash {
        spec.algos = h.clone();
    } else if let Some(h) = &preset.hash {
        spec.algos = h
            .iter()
            .map(|x| HashAlgo::from_str(x).map_err(|e| format!("preset hash: {e}")))
            .collect::<Result<_, _>>()?;
    }
    if spec.algos.is_empty() {
        return Err("no hash algorithm given".into());
    }
    spec.min_copies = a.copies.or(preset.copies).unwrap_or(2).max(1);
    spec.legacy_mhl = a.legacy_mhl || preset.legacy_mhl.unwrap_or(false);
    spec.chunk_size = a.chunk_mib.clamp(1, 256) << 20;
    // Only the tokens that name things go into reports.
    let mut shown = tokens.values.clone();
    shown.insert("date".into(), date.format("%Y-%m-%d").to_string());
    if let Some(n) = &preset.name {
        shown.insert("preset".into(), n.clone());
    }
    spec.tokens = shown;

    let formats = match (&a.report, &preset.reports) {
        (Some(r), _) => parse_formats(r)?,
        (None, Some(r)) => parse_formats(r)?,
        (None, None) => Format::ALL.to_vec(),
    };
    Ok(Built {
        spec,
        formats,
        notes,
    })
}

pub fn offload(a: OffloadArgs, journal: &mut Journal, library: &Path, json: bool) -> ExitCode {
    let built = match build(&a) {
        Ok(b) => b,
        Err(e) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "usage_error", "error": e })
                );
            } else {
                eprintln!("{e}");
            }
            return ExitCode::from(1);
        }
    };
    if !json {
        for n in &built.notes {
            eprintln!("  WARNING: {n}");
        }
    }
    if a.dry_run {
        return dry_run(&built, journal, json);
    }
    let Built { spec, formats, .. } = built;
    run(json, &formats, Some(library), |opts, on_event| {
        wrangle_core::start(&spec, journal, opts, on_event)
    })
}

fn dry_run(b: &Built, journal: &Journal, json: bool) -> ExitCode {
    let res = wrangle_core::preview(&b.spec, journal, &RunOptions::default(), &mut |_| {});
    match res {
        Ok(p) => {
            if json {
                let v = serde_json::json!({
                    "outcome": "dry_run",
                    "preview": p,
                    "tokens": b.spec.tokens,
                    "notes": b.notes,
                    "reports": b.formats,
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
                b.spec.mode.as_str(),
                algos.join(", "),
                b.spec.min_copies
            );
            if !b.spec.tokens.is_empty() {
                println!("tokens:");
                for (k, v) in &b.spec.tokens {
                    println!("  {k:<12} {v}");
                }
            }
            for w in &p.warnings {
                println!("WARNING: {w}");
            }
            for n in &b.notes {
                println!("WARNING: {n}");
            }
            println!("\npreflight passed.");
            ExitCode::SUCCESS
        }
        Err(JobError::Preflight(e)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "outcome": "preflight_refused", "error": e.to_string() })
                );
            } else {
                eprintln!("preflight refused:\n  {e}");
            }
            ExitCode::from(4)
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct T {
        #[command(flatten)]
        a: OffloadArgs,
    }

    #[test]
    fn preset_and_flags_merge() {
        let dir = tempfile::tempdir().unwrap();
        let preset = dir.path().join("p.toml");
        std::fs::write(
            &preset,
            r#"
            name = "Feature"
            path = "{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}"
            destinations = ["/Volumes/RAID"]
            hash = ["md5"]
            reports = ["csv"]
            [tokens]
            production = "Night"
            shootday = "2"
            [[camera_rules]]
            pattern = '^A\d{3}'
            camera = "A"
            "#,
        )
        .unwrap();
        let t = T::parse_from([
            "x",
            "/Volumes/A003",
            "-d",
            "/Volumes/SHUTTLE",
            "--preset",
            preset.to_str().unwrap(),
            "--token",
            "shootday=3",
            "--date",
            "2026-12-03",
        ]);
        let b = build(&t.a).unwrap();
        assert_eq!(
            b.spec.destinations,
            vec![
                PathBuf::from("/Volumes/RAID"),
                PathBuf::from("/Volumes/SHUTTLE")
            ]
        );
        assert_eq!(b.spec.subfolder, PathBuf::from("Night/20261203_Day03/A"));
        assert_eq!(b.spec.algos, vec![HashAlgo::Md5]);
        assert_eq!(b.formats, vec![Format::Csv]);
        assert_eq!(b.spec.tokens["preset"], "Feature");
        assert_eq!(b.spec.tokens["camera"], "A");
    }

    #[test]
    fn missing_token_is_a_usage_error() {
        let t = T::parse_from(["x", "/Volumes/A003", "-d", "/tmp", "--path", "{production}"]);
        assert!(build(&t.a).unwrap_err().contains("--token production="));
    }

    #[test]
    fn report_none_disables_reports() {
        let t = T::parse_from(["x", "/Volumes/A003", "-d", "/tmp", "--report", "none"]);
        assert!(build(&t.a).unwrap().formats.is_empty());
    }
}
