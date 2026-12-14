//! Randomized (stable-Rust) fuzzing of the ASC MHL parsers and histories,
//! plus regression tests for hostile-card findings (adversarial review,
//! "Lena"). No cargo-fuzz needed: a seeded xorshift drives the mutations,
//! so every failure is reproducible from the printed seed.
//!
//! assert the safe behaviour and fail today. Run them with
//! `cargo test -p wrangle-mhl --test hostile_fuzz -- --ignored`.

mod common;

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use wrangle_mhl::{
    legacy, parse_chain, parse_hashlist, verify_structure, write_chain, write_hashlist, ChainEntry,
    CreatorInfo, HashAction, HashList, HashValue, History, MediaHash, ProcessType, ReferenceIssue,
    VerifyOptions,
};

/// xorshift64*: tiny, deterministic, good enough for fuzzing.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn pick<T: Clone>(&mut self, v: &[T]) -> T {
        v[self.below(v.len())].clone()
    }
}

fn iterations() -> usize {
    std::env::var("WRANGLE_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4000)
}

fn seed() -> u64 {
    std::env::var("WRANGLE_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5EED_1E4A)
}

fn sample_list() -> HashList {
    let mut list = HashList::new(CreatorInfo::wrangle("0.3.0"), ProcessType::Transfer);
    list.add_ignore_patterns([".DS_Store", "ascmhl", "ascmhl/"]);
    for (i, name) in ["A001/C001.mov", "A001/C002 & <x>.mov", "Sound/S001.wav"]
        .iter()
        .enumerate()
    {
        let mut m = MediaHash::file(
            name,
            1000 + i as u64,
            None,
            vec![
                HashValue::new("xxh64", format!("{:016x}", i + 1))
                    .with_action(HashAction::Original),
                HashValue::new("md5", format!("{:032x}", i + 7)).with_action(HashAction::Verified),
            ],
        )
        .unwrap();
        if i == 2 {
            m.previous_path = Some("Sound/old.wav".into());
        }
        list.hashes.push(m);
    }
    list
}

const TOKENS: &[&[u8]] = &[
    b"<",
    b">",
    b"</",
    b"/>",
    b"&",
    b"&amp;",
    b"&#0;",
    b"&#x110000;",
    b"&#13;",
    b"&lt;",
    b"<!DOCTYPE x [<!ENTITY e \"ee\">]>",
    b"<![CDATA[",
    b"]]>",
    b"<?pi?>",
    b"<!--",
    b"-->",
    b"<hash>",
    b"</hash>",
    b"<path>",
    b"</path>",
    b"<xxh64 action=\"original\">",
    b"</xxh64>",
    b"<metadata>",
    b"</metadata>",
    b"<hashes>",
    b"</hashes>",
    b"<references>",
    b"<hashlistreference><path>../x</path><c4>c4</c4></hashlistreference>",
    b"</references>",
    b"size=\"18446744073709551616\"",
    b"size=\"-1\"",
    b"action=\"bogus\"",
    b"\xff",
    b"\xc3",
    b"\x00",
    b"\n",
    b"\r",
    b" ",
    b"..",
    b"/",
    b"\\",
    b"xmlns:a=\"x\"",
    b"<a:hash>",
    b"sequencenr=\"4294967296\"",
    b"<c4>",
    b"</c4>",
    b"<hashlist sequencenr=\"1\">",
    b"</hashlist>",
    b"<ascmhldirectory>",
    b"</ascmhldirectory>",
];

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    for _ in 0..1 + rng.below(6) {
        if v.is_empty() {
            v.extend_from_slice(rng.pick(TOKENS));
            continue;
        }
        let at = rng.below(v.len() + 1);
        match rng.below(6) {
            0 => {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            1 => {
                let t = rng.pick(TOKENS);
                v.splice(at..at, t.iter().copied());
            }
            2 => {
                let end = (at + rng.below(64)).min(v.len());
                v.drain(at..end);
            }
            3 => {
                // duplicate a slice (duplicate elements / entries)
                let end = (at + rng.below(200)).min(v.len());
                let piece = v[at.min(end)..end].to_vec();
                let to = rng.below(v.len() + 1);
                v.splice(to..to, piece);
            }
            4 => v.truncate(at),
            _ => {
                let b = rng.next() as u8;
                v.insert(at.min(v.len()), b);
            }
        }
    }
    v
}

/// Every parser on arbitrary bytes: no panic; anything that parses must
/// round-trip through the writer.
fn check_bytes(data: &[u8]) {
    if let Ok(list) = parse_hashlist(data) {
        if let Ok(bytes) = write_hashlist(&list) {
            let again = parse_hashlist(&bytes).expect("re-parse of written hash list");
            assert_eq!(write_hashlist(&again).expect("re-write"), bytes);
        }
    }
    if let Ok(chain) = parse_chain(data) {
        if let Ok(bytes) = write_chain(&chain) {
            assert_eq!(parse_chain(&bytes).expect("re-parse chain"), chain);
        }
    }
    let _ = legacy::parse_legacy(data);
}

fn run_case(seed: u64, i: usize, data: &[u8]) {
    let r = catch_unwind(AssertUnwindSafe(|| check_bytes(data)));
    if r.is_err() {
        let p = std::env::temp_dir().join(format!("wrangle-mhl-crash-{seed}-{i}.bin"));
        let _ = fs::write(&p, data);
        panic!("parser panicked (seed {seed}, iteration {i}); input saved to {p:?}");
    }
}

#[test]
fn mutated_hashlists_and_chains_never_panic() {
    let seed = seed();
    let mut rng = Rng(seed | 1);
    let list = write_hashlist(&sample_list()).unwrap();
    let chain = write_chain(&[ChainEntry {
        sequence_nr: Some(1),
        path: "0001_A_2026-12-03_124034Z.mhl".into(),
        format: "c4".into(),
        value: "c4abc".into(),
    }])
    .unwrap();
    let bases = [list, chain];
    for i in 0..iterations() {
        let base = rng.pick(&bases);
        let data = mutate(&mut rng, &base);
        run_case(seed, i, &data);
    }
}

/// Random element trees from the MHL vocabulary: arbitrary nesting and
/// order, so the parser's context matching sees impossible shapes.
#[test]
fn random_trees_never_panic() {
    const NAMES: &[&str] = &[
        "hashlist",
        "creatorinfo",
        "creationdate",
        "tool",
        "processinfo",
        "process",
        "hashes",
        "hash",
        "directoryhash",
        "path",
        "previousPath",
        "xxh64",
        "md5",
        "c4",
        "content",
        "structure",
        "roothash",
        "references",
        "hashlistreference",
        "metadata",
        "ignore",
        "pattern",
        "ascmhldirectory",
        "author",
        "x",
    ];
    const TEXTS: &[&str] = &[
        "",
        "a.bin",
        "2026-12-03T12:40:34+01:00",
        "transfer",
        "original",
        "0dec622f2245edb4",
        "../../etc/passwd",
        "/abs",
        "a\\b",
        "&amp;",
        "\u{202e}",
        "ok",
    ];
    fn gen(rng: &mut Rng, depth: usize, out: &mut String) {
        let name = rng.pick(NAMES);
        out.push('<');
        out.push_str(name);
        if rng.below(4) == 0 {
            out.push_str(" action=\"original\" size=\"10\" sequencenr=\"1\"");
        }
        if depth > 70 || rng.below(4) == 0 {
            out.push_str("/>");
            return;
        }
        out.push('>');
        for _ in 0..rng.below(4) {
            if rng.below(2) == 0 {
                out.push_str(rng.pick(TEXTS));
            } else {
                gen(rng, depth + 1, out);
            }
        }
        out.push_str("</");
        out.push_str(name);
        out.push('>');
    }
    let seed = seed() ^ 0xA5A5;
    let mut rng = Rng(seed | 1);
    for i in 0..iterations() {
        let mut s = String::from("<?xml version=\"1.0\"?>");
        gen(&mut rng, 0, &mut s);
        run_case(seed, i, s.as_bytes());
    }
}

/// Mutated generation and chain files inside a real `ascmhl/` folder:
/// opening the history and a structure verify must not panic.
#[test]
fn mutated_history_folders_never_panic() {
    let seed = seed() ^ 0x7777;
    let mut rng = Rng(seed | 1);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("CARD");
    common::write(&root, "A001/C001.mov", b"clip");
    let mut h = History::open(&root).unwrap();
    h.write_generation(sample_list()).unwrap();
    let gen = h.latest().unwrap().file_name.clone();
    let gen_path = root.join("ascmhl").join(&gen);
    let chain_path = root.join("ascmhl").join("ascmhl_chain.xml");
    let gen_bytes = fs::read(&gen_path).unwrap();
    let chain_bytes = fs::read(&chain_path).unwrap();
    for i in 0..iterations() / 4 {
        let (g, c) = if rng.below(2) == 0 {
            (mutate(&mut rng, &gen_bytes), chain_bytes.clone())
        } else {
            (gen_bytes.clone(), mutate(&mut rng, &chain_bytes))
        };
        fs::write(&gen_path, &g).unwrap();
        fs::write(&chain_path, &c).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(h) = History::open(&root) {
                let _ = h.chain_issues();
                let _ = h.recorded_paths();
                let _ = h.recorded_hashes("A001/C001.mov");
                let _ = h.classify("A001/C001.mov", "xxh64", "0000000000000001");
            }
            let _ = verify_structure(&root, &VerifyOptions::default());
        }));
        assert!(
            r.is_ok(),
            "history code panicked (seed {seed}, iteration {i})"
        );
    }
}

/// File names with XML specials, whitespace and Unicode survive a
/// write/parse round trip byte for byte; names XML cannot hold are refused
/// by the writer (never written as a broken document).
#[test]
fn odd_names_round_trip_or_are_refused() {
    let seed = seed() ^ 0x0DD;
    let mut rng = Rng(seed | 1);
    const PIECES: &[&str] = &[
        "&", "<", ">", "\"", "'", "\n", "\r", "\r\n", "\t", " ", "  ", ".", "..x", "é", "e\u{301}",
        "🎬", "\u{202e}", "\u{200b}", "]]>", "<!--", "&amp;", "\u{1}", "\u{fffe}", "\u{7f}",
        "\u{85}", "clip", "A001", "\u{feff}",
    ];
    for i in 0..iterations() {
        let mut name = String::new();
        for _ in 0..1 + rng.below(5) {
            name.push_str(rng.pick(PIECES));
        }
        if name.contains('/') || name == "." || name == ".." {
            continue;
        }
        let mut list = HashList::new(CreatorInfo::wrangle("0.3.0"), ProcessType::Transfer);
        let path = format!("dir/{name}");
        let Ok(m) = MediaHash::file(
            &path,
            1,
            None,
            vec![HashValue::new("xxh64", "0000000000000001").with_action(HashAction::Original)],
        ) else {
            continue;
        };
        list.hashes.push(m);
        match write_hashlist(&list) {
            Ok(bytes) => {
                let again = parse_hashlist(&bytes).unwrap_or_else(|e| {
                    panic!("iteration {i}: {name:?} written but unreadable: {e}")
                });
                assert_eq!(again.hashes[0].path, path, "iteration {i}: name changed");
            }
            Err(_) => {
                // Must only refuse characters XML 1.0 cannot carry.
                let illegal = name.chars().any(|c| {
                    !(c == '\t'
                        || c == '\n'
                        || c == '\r'
                        || ('\u{20}'..='\u{d7ff}').contains(&c)
                        || ('\u{e000}'..='\u{fffd}').contains(&c)
                        || c >= '\u{10000}')
                });
                assert!(illegal, "iteration {i}: refused a storable name {name:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Regression tests for confirmed findings. They assert the safe behaviour.
// ---------------------------------------------------------------------------

fn history_with(root: &Path, mutate: impl FnOnce(&mut HashList)) -> History {
    common::write(root, "a.bin", b"data");
    let mut h = History::open(root).unwrap();
    let mut list = HashList::new(CreatorInfo::wrangle("0.3.0"), ProcessType::InPlace);
    list.hashes.push(
        MediaHash::file(
            "a.bin",
            4,
            None,
            vec![HashValue::new("xxh64", "0000000000000000").with_action(HashAction::Original)],
        )
        .unwrap(),
    );
    mutate(&mut list);
    h.write_generation(list).unwrap();
    History::open(root).unwrap()
}

/// A `<hashlistreference><path>` of `../…` makes `verify` hash a file
/// outside the verified folder (verify.rs: `local_path(history.root(),
/// &r.path)` keeps `..`). It should be reported as missing/invalid without
/// touching the outside file.
#[test]
fn reference_paths_stay_inside_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("SECRET.bin");
    fs::write(&outside, b"not part of the card").unwrap();
    let root = dir.path().join("CARD");
    history_with(&root, |l| {
        l.references.push(wrangle_mhl::HashListReference {
            path: "../SECRET.bin".into(),
            c4: "c4bogus".into(),
        })
    });
    let report = verify_structure(&root, &VerifyOptions::default()).unwrap();
    // Today: ReferenceIssue::Modified with the outside file's C4 (it was read).
    for r in &report.reference_issues {
        assert!(
            !matches!(r, ReferenceIssue::Modified { .. }),
            "a file outside the root was read and hashed: {r:?}"
        );
    }
}

/// `local_path` must never produce a path outside `root`.
#[test]
fn local_path_never_leaves_root() {
    let root = Path::new("/card");
    for p in ["../x", "a/../../x", "..", "./../x"] {
        let l = wrangle_mhl::local_path(root, p);
        assert!(
            l.as_ref()
                .is_none_or(|l| !l.components().any(|c| c == std::path::Component::ParentDir)),
            "{p:?} -> {l:?}"
        );
    }
}

/// A generation numbered u32::MAX on a card: the next generation number
/// overflows (history.rs `g.number + 1`). Debug builds panic; release
/// builds wrap and write `0000_…mhl` with `sequencenr="0"`.
#[test]
fn generation_number_overflow_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("CARD");
    let h = history_with(&root, |_| {});
    let g = h.latest().unwrap().file_name.clone();
    let renamed = format!("4294967295_{}", g.split_once('_').unwrap().1);
    fs::rename(
        root.join("ascmhl").join(&g),
        root.join("ascmhl").join(&renamed),
    )
    .unwrap();
    let chain = root.join("ascmhl").join("ascmhl_chain.xml");
    let c = fs::read_to_string(&chain).unwrap().replace(&g, &renamed);
    fs::write(&chain, c).unwrap();
    // Refused when the history is read, or when the next generation starts.
    let Ok(h) = History::open(&root) else {
        return;
    };
    let r = catch_unwind(AssertUnwindSafe(|| {
        h.start_generation(HashList::new(
            CreatorInfo::wrangle("0.3.0"),
            ProcessType::Transfer,
        ))
        .map(|w| w.number())
    }));
    match r {
        Err(_) => panic!("start_generation panicked (u32 overflow)"),
        Ok(Ok(n)) => panic!("start_generation accepted and numbered the next generation {n}"),
        Ok(Err(_)) => {} // refused: fine
    }
}

/// 20k duplicate entries for one file: `entries_for` is quadratic
/// (`Vec::contains` on every key and position). Should stay well under a
/// second.
#[test]
fn duplicate_entries_are_not_quadratic() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("CARD");
    let h = history_with(&root, |l| {
        let first = l.hashes[0].clone();
        for _ in 0..40_000 {
            l.hashes.push(first.clone());
        }
    });
    let t = std::time::Instant::now();
    let _ = h.recorded_hashes("a.bin");
    let _ = h.original_entry("a.bin");
    let _ = h.first_hash("a.bin", "xxh64");
    assert!(
        t.elapsed() < std::time::Duration::from_secs(1),
        "3 lookups took {:?}",
        t.elapsed()
    );
}

/// A crash between moving a generation into place and listing it in the
/// chain: the next write completes the chain instead of leaving a history
/// that fails its own check. With and without an earlier generation.
#[test]
fn an_interrupted_generation_write_is_completed() {
    for earlier in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("CARD");
        let mut h = history_with(&root, |_| {});
        if earlier {
            let list = HashList::new(CreatorInfo::wrangle("0.3.0"), ProcessType::Transfer);
            h.write_generation(list).unwrap();
        }
        let chain = root.join("ascmhl").join("ascmhl_chain.xml");
        // Undo the last chain update (or the whole chain file).
        let mut h = History::open(&root).unwrap();
        let last = h.latest().unwrap().file_name.clone();
        if earlier {
            let c = fs::read_to_string(&chain).unwrap();
            let start = c.rfind("  <hashlist").unwrap();
            let end = c[start..].find("</hashlist>\n").unwrap() + start + 12;
            fs::write(&chain, format!("{}{}", &c[..start], &c[end..])).unwrap();
        } else {
            fs::remove_file(&chain).unwrap();
        }
        h = History::open(&root).unwrap();
        assert!(!h.chain_issues().is_empty(), "the crash state is broken");
        assert!(h.complete_interrupted_write().unwrap());
        let h = History::open(&root).unwrap();
        assert_eq!(h.chain_issues(), vec![], "earlier: {earlier}");
        assert_eq!(h.chain().last().unwrap().path, last);
    }

    // A changed generation is not "completed": that is damage.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("CARD");
    let h = history_with(&root, |_| {});
    let g = root.join("ascmhl").join(&h.latest().unwrap().file_name);
    let mut b = fs::read(&g).unwrap();
    b.push(b'\n');
    fs::write(&g, b).unwrap();
    let mut h = History::open(&root).unwrap();
    assert!(!h.complete_interrupted_write().unwrap());
    assert!(!h.chain_issues().is_empty());
}
