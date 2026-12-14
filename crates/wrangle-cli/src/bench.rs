//! `wrangle bench`: a reproducible speed test with the real engine
//! (uncached reads, full flush, readback), plan §7.1.
//!
//! Each destination gets a fresh `.wrangle-bench-<pid>` folder; without
//! `--src`, test data (incompressible, from a fixed seed) is generated in
//! the system temp folder. Everything the bench created is removed
//! afterwards unless `--keep` is given. Nothing else is touched.
//!
//! The offload itself runs in the daemon like any other job (it shows in
//! `wrangle status`), with no reports and one copy needed.

use clap::Args;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use wrangle_api::client::Client;
use wrangle_api::endpoint::absolute;
use wrangle_api::{HashAlgo, JobState, OffloadRequest, PresetDest, VerifyMode};

#[derive(Args)]
pub struct BenchArgs {
    /// Destination folders to test (each gets a temporary sub-folder).
    #[arg(short, long = "dest", required = true)]
    dest: Vec<PathBuf>,
    /// Source folder to read (e.g. a card). Default: generated test data.
    #[arg(long)]
    src: Option<PathBuf>,
    /// Size of generated test data in MiB (ignored with --src).
    #[arg(long, default_value_t = 2048)]
    size_mib: u64,
    /// Number of generated files the size is split into.
    #[arg(long, default_value_t = 4)]
    files: u64,
    #[arg(short, long, default_value = "source+dest")]
    mode: VerifyMode,
    #[arg(long = "hash", default_value = "xxh64", value_delimiter = ',')]
    hash: Vec<HashAlgo>,
    /// I/O buffer size in MiB.
    #[arg(long, default_value_t = 8)]
    chunk_mib: usize,
    /// Keep the copies and generated data.
    #[arg(long)]
    keep: bool,
}

#[derive(Serialize)]
struct BenchResult {
    bytes: u64,
    files: usize,
    mode: VerifyMode,
    algos: Vec<HashAlgo>,
    destinations: usize,
    copy_secs: f64,
    verify_secs: f64,
    /// Source bytes per second through the copy stage (each byte written to
    /// every destination).
    copy_mb_s: f64,
    /// Bytes read back per second in the verify stage (all destinations,
    /// plus the source in source+dest).
    verify_mb_s: f64,
    outcome: String,
    cache_bypass: Vec<wrangle_api::CacheBypass>,
    sync: Vec<Option<wrangle_api::SyncMethod>>,
}

/// Fills `path` with `len` incompressible bytes from a fixed seed.
fn generate(path: &Path, len: u64, seed: u64) -> std::io::Result<()> {
    let mut f = std::fs::File::create_new(path)?;
    let mut x = seed | 1;
    let mut buf = vec![0u8; 1 << 20];
    let mut left = len;
    while left > 0 {
        for c in buf.chunks_exact_mut(8) {
            // xorshift64*
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            c.copy_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
        }
        let n = left.min(buf.len() as u64) as usize;
        f.write_all(&buf[..n])?;
        left -= n as u64;
    }
    f.sync_all()
}

pub fn bench(c: &mut Client, a: BenchArgs, json: bool) -> ExitCode {
    let tag = format!(".wrangle-bench-{}", std::process::id());
    let mut created: Vec<PathBuf> = Vec::new();
    let res = run_bench(c, &a, &tag, &mut created, json);
    if !a.keep {
        for p in created.iter().rev() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
    match res {
        Ok(r) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&r).expect("json"));
            } else {
                let algos: Vec<&str> = r.algos.iter().map(|a| a.name()).collect();
                println!(
                    "\n{} in {} files -> {} destination(s), {}, {}",
                    crate::human(r.bytes as f64),
                    r.files,
                    r.destinations,
                    r.mode.as_str(),
                    algos.join(",")
                );
                println!("copy    {:7.1} s   {:8.1} MB/s", r.copy_secs, r.copy_mb_s);
                if r.verify_secs > 0.0 {
                    println!(
                        "verify  {:7.1} s   {:8.1} MB/s read back",
                        r.verify_secs, r.verify_mb_s
                    );
                }
                let sync: Vec<&str> = r
                    .sync
                    .iter()
                    .map(|s| crate::render::sync_text(*s))
                    .collect();
                println!(
                    "result: {}; read back with {}; flushed with {}",
                    r.outcome,
                    crate::render::bypass_text(&r.cache_bypass),
                    sync.join(", ")
                );
                if a.keep {
                    println!("kept:");
                    for p in &created {
                        println!("  {}", p.display());
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("bench failed: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_bench(
    c: &mut Client,
    a: &BenchArgs,
    tag: &str,
    created: &mut Vec<PathBuf>,
    json: bool,
) -> Result<BenchResult, String> {
    let source = match &a.src {
        Some(s) => absolute(s),
        None => {
            let base = absolute(&std::env::temp_dir().join(tag));
            std::fs::create_dir(&base).map_err(|e| format!("{}: {e}", base.display()))?;
            created.push(base.clone());
            let src = base.join("BENCH");
            std::fs::create_dir(&src).map_err(|e| e.to_string())?;
            let n = a.files.max(1);
            let each = (a.size_mib << 20) / n;
            if !json {
                eprintln!(
                    "generating {} of test data in {} …",
                    crate::human((each * n) as f64),
                    src.display()
                );
            }
            for i in 0..n {
                generate(&src.join(format!("BENCH_{i:03}.bin")), each, 0x5eed + i)
                    .map_err(|e| e.to_string())?;
            }
            src
        }
    };
    let mut dests = Vec::new();
    for d in &a.dest {
        let p = absolute(&d.join(tag));
        std::fs::create_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        created.push(p.clone());
        dests.push(p);
    }
    let req = OffloadRequest {
        source,
        destinations: dests.into_iter().map(PresetDest::Path).collect(),
        mode: Some(a.mode),
        hash: Some(a.hash.clone()),
        copies: Some(1),
        reports: Some(Vec::new()),
        chunk_mib: Some(a.chunk_mib.clamp(1, 256) as u32),
        ..Default::default()
    };
    if !json {
        eprintln!("running the offload …");
    }
    let d = crate::follow::run_to_end(c, &req, json)?;
    let r = match (d.state, d.report) {
        (JobState::Finished, Some(r)) => r,
        (_, _) => {
            let why = d
                .refusal
                .map(|r| r.message)
                .or(d.reason)
                .unwrap_or_else(|| format!("job {} ended {:?}", d.job_id, d.state));
            return Err(why);
        }
    };
    let bytes = r.total_bytes;
    let copy = r.timings.copy.as_secs_f64().max(1e-9);
    let verify = r.timings.verify.as_secs_f64();
    let reads = match a.mode {
        VerifyMode::Inline => 0,
        VerifyMode::Dest => bytes * r.destinations.len() as u64,
        VerifyMode::SourceDest => bytes * (r.destinations.len() as u64 + 1),
    };
    Ok(BenchResult {
        bytes,
        files: r.files.len(),
        mode: a.mode,
        algos: r.algos.clone(),
        destinations: r.destinations.len(),
        copy_secs: copy,
        verify_secs: verify,
        copy_mb_s: bytes as f64 / copy / 1e6,
        verify_mb_s: if verify > 0.0 {
            reads as f64 / verify / 1e6
        } else {
            0.0
        },
        outcome: format!("{:?}", r.outcome).to_lowercase(),
        cache_bypass: r.cache_bypass.clone(),
        sync: r.destinations.iter().map(|d| d.sync_method).collect(),
    })
}
