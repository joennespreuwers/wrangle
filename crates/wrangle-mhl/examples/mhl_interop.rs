//! Interop driver for the `ascmhl` CI checks (`scripts/interop.sh`).
//!
//! ```text
//! mhl_interop create <root> [--hash xxh64] [--hash md5] [--transfer] [--ignore PATTERN]...
//! mhl_interop verify <root>
//! mhl_interop legacy <root>
//! ```
//!
//! `legacy` writes an MHL 1.1 file into `root` from the latest generation.
//!
//! `create` hashes every non-ignored file under `root` (nested histories are
//! referenced, not re-hashed) and writes a new generation. `verify` checks
//! the folder against its history and exits 1 on any problem.

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::process::ExitCode;
use wrangle_mhl::{verify, ProcessType, VerifyOptions};

fn usage() -> ExitCode {
    eprintln!("usage: mhl_interop create <root> [--hash F]... [--transfer] [--ignore P]...");
    eprintln!("       mhl_interop verify <root>");
    eprintln!("       mhl_interop legacy <root>");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(cmd), Some(root)) = (args.first(), args.get(1)) else {
        return usage();
    };
    let root = PathBuf::from(root);
    match cmd.as_str() {
        "create" => {
            let mut formats: Vec<&str> = Vec::new();
            let mut ignore = Vec::new();
            let mut process = ProcessType::InPlace;
            let mut it = args[2..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--hash" => match it.next().map(String::as_str) {
                        Some(f @ ("xxh64" | "md5")) => formats.push(f),
                        _ => return usage(),
                    },
                    "--ignore" => match it.next() {
                        Some(p) => ignore.push(p.clone()),
                        None => return usage(),
                    },
                    "--transfer" => process = ProcessType::Transfer,
                    _ => return usage(),
                }
            }
            if formats.is_empty() {
                formats.push("xxh64");
            }
            match common::seal(&root, &formats, process, &ignore) {
                Ok(path) => {
                    println!("wrote {}", path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "verify" => match verify(&root, &VerifyOptions::default(), common::hasher) {
            Ok(report) => {
                println!("{report}");
                if report.is_ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        "legacy" => {
            let result = wrangle_mhl::History::open(&root).and_then(|h| {
                let latest = h
                    .latest()
                    .ok_or_else(|| wrangle_mhl::Error::NoHistory(root.clone()))?;
                let start = latest.hash_list.creator_info.creation_date;
                let creator = wrangle_mhl::legacy::LegacyCreatorInfo::wrangle(
                    env!("CARGO_PKG_VERSION"),
                    start,
                    wrangle_mhl::now(),
                );
                wrangle_mhl::legacy::write_legacy_file(&root, &creator, &latest.hash_list.hashes)
            });
            match result {
                Ok(path) => {
                    println!("{}", path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => usage(),
    }
}
