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
    /// The card or folder to offload, e.g. /Volumes/A001. Or one or more
    /// files: they go into a folder named after the folder that holds them
    /// (see `--name`), and the card is never reported SAFE TO FORMAT.
    #[arg(required = true, value_name = "SOURCE")]
    source: Vec<PathBuf>,
    /// Copy only this file or folder of the source, e.g.
    /// --only CLIPS/A001C003.MOV. It keeps its place in the card folder, so
    /// the rest of the card can be added later. Repeatable.
    #[arg(long, value_name = "PATH")]
    only: Vec<PathBuf>,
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

/// The source folder, and what to copy of it (nothing: all of it).
fn source(a: &OffloadArgs) -> Result<(PathBuf, Vec<PathBuf>), String> {
    if let [one] = a.source.as_slice() {
        if a.only.is_empty() && !one.is_file() {
            return Ok((absolute(one), Vec::new()));
        }
        if !a.only.is_empty() {
            if one.is_file() {
                return Err("--only picks from a folder: give the folder as the source".into());
            }
            let root = absolute(one);
            let only = a
                .only
                .iter()
                .map(|p| match p.strip_prefix(&root) {
                    // A full path (tab completion) works too.
                    Ok(rel) => rel.to_path_buf(),
                    Err(_) => p.components().collect(),
                })
                .collect();
            return Ok((root, only));
        }
    } else if !a.only.is_empty() {
        return Err("--only needs one source folder".into());
    }
    let mut files = Vec::new();
    for p in &a.source {
        if p.is_dir() {
            return Err(format!(
                "{} is a folder: offload folders one at a time, or copy parts of one \
                 with --only",
                p.display()
            ));
        }
        let p = absolute(p);
        let missing = |e| format!("cannot read {}: {e}", p.display());
        p.symlink_metadata().map_err(missing)?;
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
            return Err(format!("{} is not a file", p.display()));
        };
        // The folder's real path; the name stays, so a symlink is refused.
        files.push(std::fs::canonicalize(dir).map_err(missing)?.join(name));
    }
    // The deepest folder that holds them all.
    let root = files[0]
        .ancestors()
        .skip(1)
        .find(|d| files.iter().all(|f| f.starts_with(d)))
        .filter(|d| d.file_name().is_some() && files.iter().all(|f| same_volume(d, f)))
        .ok_or("these files are not on one card or drive: offload them separately")?
        .to_path_buf();
    let picked = files
        .iter()
        .map(|f| f.strip_prefix(&root).expect("inside").to_path_buf())
        .collect();
    Ok((root, picked))
}

#[cfg(unix)]
fn same_volume(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((a.metadata(), b.symlink_metadata()), (Ok(x), Ok(y)) if x.dev() == y.dev())
}

/// Files on different drives have no common folder on Windows.
#[cfg(not(unix))]
fn same_volume(_: &std::path::Path, _: &std::path::Path) -> bool {
    true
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
    let (source, selection) = source(a)?;
    Ok(OffloadRequest {
        source,
        selection,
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
    // An older daemon (still busy, so not replaced) doesn't know selections
    // and would copy the whole folder.
    if !req.selection.is_empty() && !knows_selections(&c.hello.api_version) {
        return conn::fail(
            &format!(
                "the running Wrangle daemon ({}) can't copy single files yet; try again when \
                 its jobs are done",
                c.hello.daemon_version
            ),
            json,
        );
    }
    if a.dry_run {
        return dry_run(c, &req, json);
    }
    follow::start(c, &req, a.detach, json)
}

/// Selections came with API 1.3.
fn knows_selections(api: &str) -> bool {
    let mut v = api.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    (v.next().unwrap_or(0), v.next().unwrap_or(0)) >= (1, 3)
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
    if !req.selection.is_empty() {
        println!("         selected files only: the card will not be SAFE TO FORMAT");
    }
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
    fn files_become_a_selection_of_their_common_folder() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let card = base.join("A001");
        for f in ["CLIPS/A.MOV", "CLIPS/B.MOV", "AUDIO/C.WAV"] {
            let p = card.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        let args = |v: &[&str]| {
            let mut a = vec!["x".to_string()];
            a.extend(v.iter().map(|x| match x.strip_prefix('@') {
                Some(f) => card.join(f).display().to_string(),
                None => x.to_string(),
            }));
            source(&T::parse_from(a).a)
        };
        let rel = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();

        assert_eq!(
            args(&["@CLIPS/A.MOV"]).unwrap(),
            (card.join("CLIPS"), rel(&["A.MOV"]))
        );
        assert_eq!(
            args(&["@CLIPS/A.MOV", "@AUDIO/C.WAV"]).unwrap(),
            (card.clone(), rel(&["CLIPS/A.MOV", "AUDIO/C.WAV"]))
        );
        assert_eq!(
            args(&["@", "--only", "CLIPS/A.MOV", "--only", "@AUDIO"]).unwrap(),
            (card.join(""), rel(&["CLIPS/A.MOV", "AUDIO"]))
        );
        assert_eq!(args(&["@CLIPS"]).unwrap(), (card.join("CLIPS"), rel(&[])));
        assert!(args(&["@CLIPS", "@AUDIO"]).unwrap_err().contains("--only"));
        assert!(args(&["@CLIPS/A.MOV", "--only", "x"]).is_err());
        assert!(args(&["@CLIPS/A.MOV", "@nope.MOV"])
            .unwrap_err()
            .contains("cannot read"));

        assert!(knows_selections("1.3.0") && knows_selections("1.12.0"));
        assert!(!knows_selections("1.2.0"));
    }

    #[test]
    fn bad_flags_are_usage_errors() {
        let t = T::parse_from(["x", "/A", "--token", "oops"]);
        assert!(request(&t.a).unwrap_err().contains("NAME=VALUE"));
        let t = T::parse_from(["x", "/A", "--report", "pdf"]);
        assert!(request(&t.a).unwrap_err().contains("Phase 2"));
    }
}
