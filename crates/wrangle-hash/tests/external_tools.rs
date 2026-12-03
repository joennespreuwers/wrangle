//! Cross-checks every algorithm against independent tools on this machine:
//! `xxhsum`, `md5`/`md5sum`, `shasum`/`sha*sum`, and the Python ASC MHL
//! reference tool `ascmhl` (`pip install ascmhl`).
//!
//! A tool that is not installed is skipped with a note on stderr. Set
//! `WRANGLE_REQUIRE_EXTERNAL=1` to fail instead. The Python interpreter used
//! for `ascmhl` is `WRANGLE_ASCMHL_PYTHON`, default `python3`.

use std::path::Path;
use std::process::Command;
use wrangle_hash::HashAlgo;

fn samples() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty", Vec::new()),
        ("abc", b"abc".to_vec()),
        (
            "mib",
            (0..1u64 << 20).map(|i| (i * 31 % 251) as u8).collect(),
        ),
        // Not a multiple of any block size.
        (
            "odd",
            (0..3_000_017u64)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
                .collect(),
        ),
    ]
}

fn require() -> bool {
    std::env::var_os("WRANGLE_REQUIRE_EXTERNAL").is_some_and(|v| v == "1")
}

fn skip(what: &str) {
    assert!(
        !require(),
        "{what} not available and WRANGLE_REQUIRE_EXTERNAL=1"
    );
    eprintln!("skipping: {what} not available");
}

/// Runs `cmd args.. file` and returns the first hex-looking token of stdout.
fn tool_digest(cmd: &str, args: &[&str], file: &Path) -> Option<String> {
    let out = Command::new(cmd).args(args).arg(file).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    text.split_whitespace()
        // xxhsum >= 0.8 prints e.g. "XXH3_2d06800538d394c2  file".
        .map(|t| t.rsplit('_').next().unwrap_or(t))
        .find(|t| t.len() >= 16 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

/// `(command, args)` pairs, tried in order.
type Candidates = &'static [(&'static str, &'static [&'static str])];

fn first_working(candidates: Candidates, file: &Path) -> Option<String> {
    candidates
        .iter()
        .find_map(|(cmd, args)| tool_digest(cmd, args, file))
}

#[test]
fn cli_tools_agree() {
    let dir = tempfile::tempdir().unwrap();
    let table: &[(HashAlgo, Candidates)] = &[
        (HashAlgo::Xxh64, &[("xxhsum", &["-H1"])]),
        (HashAlgo::Xxh3, &[("xxhsum", &["-H3"])]),
        (HashAlgo::Xxh128, &[("xxhsum", &["-H2"])]),
        (HashAlgo::Md5, &[("md5sum", &[]), ("md5", &["-q"])]),
        (
            HashAlgo::Sha1,
            &[("sha1sum", &[]), ("shasum", &["-a", "1"])],
        ),
        (
            HashAlgo::Sha256,
            &[("sha256sum", &[]), ("shasum", &["-a", "256"])],
        ),
    ];
    for (name, data) in samples() {
        let file = dir.path().join(name);
        std::fs::write(&file, &data).unwrap();
        for (algo, candidates) in table {
            match first_working(candidates, &file) {
                Some(want) => {
                    assert_eq!(algo.digest(&data).to_mhl_string(), want, "{algo} of {name}")
                }
                None => skip(&format!("a CLI tool for {algo}")),
            }
        }
    }
}

const ASCMHL_SCRIPT: &str = r#"
import sys
from ascmhl import hasher
path = sys.argv[1]
for f in sys.argv[2:]:
    print(f, hasher.hash_file(path, f))
"#;

#[test]
fn ascmhl_agrees() {
    let python = std::env::var("WRANGLE_ASCMHL_PYTHON").unwrap_or_else(|_| "python3".into());
    let dir = tempfile::tempdir().unwrap();
    let algos: Vec<HashAlgo> = HashAlgo::ALL
        .into_iter()
        .filter(|a| a.in_ascmhl())
        .collect();
    for (name, data) in samples() {
        let file = dir.path().join(name);
        std::fs::write(&file, &data).unwrap();
        let out = Command::new(&python)
            .arg("-I")
            .arg("-c")
            .arg(ASCMHL_SCRIPT)
            .arg(&file)
            .args(algos.iter().map(|a| a.name()))
            .output();
        let out = match out {
            Ok(o) if o.status.success() => String::from_utf8(o.stdout).unwrap(),
            _ => return skip("python ascmhl"),
        };
        let mut seen = 0;
        for line in out.lines() {
            let (fmt, want) = line.split_once(' ').unwrap();
            let algo: HashAlgo = fmt.parse().unwrap();
            assert_eq!(algo.digest(&data).to_mhl_string(), want, "{algo} of {name}");
            seen += 1;
        }
        assert_eq!(seen, algos.len());
    }
}
