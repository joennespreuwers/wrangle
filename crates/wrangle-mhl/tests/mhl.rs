mod common;

use common::{copy_dir, fixture, hasher, seal, write};
use std::fs;
use std::path::Path;
use wrangle_mhl::*;

fn sample_list() -> HashList {
    let ts = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
    let mut list = HashList::new(
        CreatorInfo {
            creation_date: ts("2026-12-03T13:40:34+01:00"),
            hostname: "dit-cart.local".into(),
            tool: Tool {
                name: "Wrangle".into(),
                version: Some("0.0.1".into()),
            },
            authors: vec![Author {
                name: Some("Ana & Bo <DIT>".into()),
                email: Some("dit@example.com".into()),
                phone: None,
                role: Some("DIT".into()),
            }],
            location: Some("Stage 3".into()),
            comment: Some("Day 3 \"A\" cam".into()),
        },
        ProcessType::Transfer,
    );
    list.add_ignore_patterns(["*.tmp".to_string(), ".DS_Store".to_string()]);
    list.root_hash = vec![HashValue {
        format: "xxh64".into(),
        value: "e689c8dc156dc900".into(),
        structure: Some("1cf7436988bf52cd".into()),
        action: None,
        hash_date: Some(ts("2026-12-03T13:40:34.928866+01:00")),
    }];
    list.hashes.push(MediaHash {
        path: "Clips/A001C001.mov".into(),
        is_directory: false,
        size: Some(123456789),
        creation_date: None,
        last_modification_date: Some(ts("2026-12-01T09:00:00-05:00")),
        hashes: vec![
            // Deliberately out of schema order: the writer sorts.
            HashValue::new("xxh64", "71d2dfb69f566eaa")
                .with_action(HashAction::Original)
                .with_hash_date(ts("2026-12-03T13:40:34.000001+01:00")),
            HashValue::new("md5", "591785b794601e212b260e25925636fd")
                .with_action(HashAction::Original),
        ],
        previous_path: None,
    });
    list.hashes.push(MediaHash {
        path: "Clips".into(),
        is_directory: true,
        size: None,
        creation_date: None,
        last_modification_date: Some(ts("2026-12-01T09:00:00+00:00")),
        hashes: vec![HashValue {
            format: "xxh64".into(),
            value: "722f910550449bd9".into(),
            structure: Some("dada57e09b52a284".into()),
            action: None,
            hash_date: None,
        }],
        previous_path: Some("Old".into()),
    });
    list.references.push(HashListReference {
        path: "A001/ascmhl/0001_A001_2026-12-03_124034Z.mhl".into(),
        c4: c4_of_bytes(b"x"),
    });
    list
}

#[test]
fn round_trip_hashlist() {
    let list = sample_list();
    let bytes = write_hashlist(&list).unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.contains(
        "<author role=\"DIT\" email=\"dit@example.com\">Ana &amp; Bo &lt;DIT&gt;</author>"
    ));
    assert!(text.contains("<comment>Day 3 \"A\" cam</comment>"));
    let md5_pos = text.find("<md5").unwrap();
    let xxh_pos = text.find("<xxh64 action").unwrap();
    assert!(md5_pos < xxh_pos, "hash formats must be in schema order");

    let parsed = parse_hashlist(&bytes).unwrap();
    // Parsing sorts nothing; compare after sorting hashes like the writer.
    let mut expected = list.clone();
    expected.hashes[0].hashes.reverse();
    assert_eq!(parsed, expected);
    assert_eq!(write_hashlist(&parsed).unwrap(), bytes);
}

#[test]
fn round_trip_chain() {
    let entries = vec![
        ChainEntry {
            sequence_nr: Some(1),
            path: "0001_A001_2026-12-03_124034Z.mhl".into(),
            format: "c4".into(),
            value: c4_of_bytes(b"1"),
        },
        ChainEntry {
            sequence_nr: Some(2),
            path: "0002_A001_2026-12-03_124035Z.mhl".into(),
            format: "c4".into(),
            value: c4_of_bytes(b"2"),
        },
    ];
    let bytes = write_chain(&entries).unwrap();
    assert_eq!(parse_chain(&bytes).unwrap(), entries);
}

/// Files written by ascmhl 1.2 re-serialize to identical bytes.
#[test]
fn ascmhl_files_reserialize_byte_identical() {
    let day = fixture("Day");
    let files = [
        "ascmhl/0001_Day_2026-12-03_124035Z.mhl",
        "A001/ascmhl/0001_A001_2026-12-03_124034Z.mhl",
        "A001/ascmhl/0002_A001_2026-12-03_124035Z.mhl",
    ];
    for f in files {
        let bytes = fs::read(local_path(&day, f).unwrap()).unwrap();
        let list = parse_hashlist(&bytes).unwrap();
        assert_eq!(write_hashlist(&list).unwrap(), bytes, "{f}");
    }
    for f in ["ascmhl/ascmhl_chain.xml", "A001/ascmhl/ascmhl_chain.xml"] {
        let bytes = fs::read(local_path(&day, f).unwrap()).unwrap();
        let chain = parse_chain(&bytes).unwrap();
        assert_eq!(write_chain(&chain).unwrap(), bytes, "{f}");
    }
}

#[test]
fn verifies_ascmhl_nested_history() {
    let report = verify(fixture("Day"), &VerifyOptions::default(), hasher).unwrap();
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.histories, vec!["", "A001"]);
    assert_eq!(
        report.verified,
        vec!["A001/a.txt", "A001/sub/b.txt", "top.txt"]
    );

    let h = History::open(fixture("Day").join("A001")).unwrap();
    assert_eq!(h.generations().len(), 2);
    assert_eq!(
        h.classify("a.txt", "xxh64", "E4C191D091BD8853"),
        HashAction::Verified
    );
    assert_eq!(
        h.classify("a.txt", "xxh64", "0000000000000000"),
        HashAction::Failed
    );
    assert_eq!(h.classify("a.txt", "sha1", "00"), HashAction::Verified);
    assert_eq!(h.classify("zzz.txt", "xxh64", "00"), HashAction::Original);
}

#[test]
fn write_then_verify_and_detect_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("A001");
    write(&root, "Clips/C001.mov", b"clip one");
    write(&root, "Clips/C002.mov", b"clip two");
    write(&root, "Sound/S001.wav", b"sound");
    write(&root, "empty.txt", b"");

    let first = seal(&root, &["xxh64", "md5"], ProcessType::Transfer, &[]).unwrap();
    let name = first.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("0001_A001_") && name.ends_with("Z.mhl"),
        "{name}"
    );
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.verified.len(), 4);

    // Second generation: all verified, appended to the chain.
    let second = seal(&root, &["xxh64"], ProcessType::InPlace, &[]).unwrap();
    let h = History::open(&root).unwrap();
    assert_eq!(h.generations().len(), 2);
    assert_eq!(h.chain().len(), 2);
    assert!(h.chain_issues().is_empty());
    let g2 = parse_hashlist(&fs::read(&second).unwrap()).unwrap();
    assert!(g2.hashes.iter().all(|m| m
        .hashes
        .iter()
        .all(|v| v.action == Some(HashAction::Verified))));

    // Structure-only check passes without reading contents.
    let report = verify_structure(&root, &VerifyOptions::default()).unwrap();
    assert!(report.is_ok() && !report.contents_checked && report.verified.is_empty());

    // Same size, different bytes → hash mismatch. Different size → size mismatch.
    write(&root, "Clips/C001.mov", b"clip ONE");
    write(&root, "Clips/C002.mov", b"longer clip two");
    fs::remove_file(local_path(&root, "Sound/S001.wav").unwrap()).unwrap();
    write(&root, "Sound/S002.wav", b"new");
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(!report.is_ok());
    assert_eq!(report.missing, vec!["Sound/S001.wav"]);
    assert_eq!(report.new_files, vec!["Sound/S002.wav"]);
    assert_eq!(report.hash_mismatches.len(), 1);
    assert_eq!(report.hash_mismatches[0].path, "Clips/C001.mov");
    assert_eq!(report.size_mismatches.len(), 1);
    assert_eq!(report.size_mismatches[0].path, "Clips/C002.mov");
    assert_eq!(report.size_mismatches[0].expected, 8);

    // A hasher that knows no recorded format leaves files unverifiable.
    write(&root, "Clips/C001.mov", b"clip one");
    let report = verify(&root, &VerifyOptions::default(), |_: &Path, _: &str| {
        Ok(None)
    })
    .unwrap();
    assert!(report.unverifiable.contains(&"Clips/C001.mov".to_string()));
}

#[test]
fn ignore_patterns() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("CARD");
    write(&root, "C001.mov", b"a");
    write(&root, ".DS_Store", b"junk");
    write(&root, "sub/._C001.mov", b"appledouble");
    write(&root, "cache/x.bin", b"cache");
    let extra = vec!["._*".to_string(), "cache/".to_string()];
    let gen = seal(&root, &["xxh64"], ProcessType::InPlace, &extra).unwrap();

    let list = parse_hashlist(&fs::read(&gen).unwrap()).unwrap();
    assert_eq!(
        list.ignore_patterns,
        vec![".DS_Store", "ascmhl", "ascmhl/", "._*", "cache/"]
    );
    let paths: Vec<_> = list.hashes.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["C001.mov"]);

    // Junk appearing or disappearing later is not reported.
    write(&root, "more/.DS_Store", b"junk");
    write(&root, "cache/y.bin", b"cache");
    fs::remove_file(root.join(".DS_Store")).unwrap();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(report.is_ok(), "{report}");

    // Non-ignored new files are reported, unless ignored by an extra pattern.
    write(&root, "notes.txt", b"n");
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert_eq!(report.new_files, vec!["notes.txt"]);
    let opts = VerifyOptions {
        extra_ignore: vec!["*.txt".into()],
    };
    assert!(verify(&root, &opts, hasher).unwrap().is_ok());

    // A recorded file that later matches an ignore pattern is not "missing".
    fs::remove_file(root.join("C001.mov")).unwrap();
    let opts = VerifyOptions {
        extra_ignore: vec!["*.txt".into(), "*.mov".into()],
    };
    assert!(verify(&root, &opts, hasher).unwrap().is_ok());
}

#[test]
fn chain_tampering_is_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("A002");
    write(&root, "C001.mov", b"a");
    let g1 = seal(&root, &["xxh64"], ProcessType::InPlace, &[]).unwrap();
    let g2 = seal(&root, &["xxh64"], ProcessType::InPlace, &[]).unwrap();
    assert!(verify(&root, &VerifyOptions::default(), hasher)
        .unwrap()
        .is_ok());

    // Edit a generation (change the hostname): the chain c4 no longer matches.
    let original = fs::read_to_string(&g1).unwrap();
    let tampered = original.replacen("<hostname>", "<hostname>x", 1);
    fs::write(&g1, &tampered).unwrap();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(!report.is_ok());
    assert!(matches!(
        &report.chain_issues[..],
        [HistoryChainIssue {
            issue: ChainIssue::ModifiedGeneration { .. },
            ..
        }]
    ));
    fs::write(&g1, &original).unwrap();

    // Delete a generation.
    let g2_bytes = fs::read(&g2).unwrap();
    fs::remove_file(&g2).unwrap();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(matches!(
        &report.chain_issues[..],
        [HistoryChainIssue {
            issue: ChainIssue::MissingGeneration { .. },
            ..
        }]
    ));
    fs::write(&g2, &g2_bytes).unwrap();

    // Add a generation behind the chain's back.
    let extra = g2.with_file_name("0003_A002_2026-12-03_000000Z.mhl");
    fs::write(&extra, &g2_bytes).unwrap();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(matches!(
        &report.chain_issues[..],
        [HistoryChainIssue {
            issue: ChainIssue::UnchainedGeneration { .. },
            ..
        }]
    ));
    fs::remove_file(&extra).unwrap();

    // Remove the chain file: reported, and writing refuses to continue.
    let chain = root.join("ascmhl").join(CHAIN_FILE);
    fs::remove_file(&chain).unwrap();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    assert!(report
        .chain_issues
        .iter()
        .any(|i| i.issue == ChainIssue::MissingChainFile));
    assert!(matches!(
        seal(&root, &["xxh64"], ProcessType::InPlace, &[]),
        Err(Error::MissingChain(_))
    ));
}

#[test]
fn nested_histories() {
    let tmp = tempfile::tempdir().unwrap();
    let day = tmp.path().join("Day03");
    write(&day, "A001/Clips/C001.mov", b"card a");
    write(&day, "B001/Clips/C001.mov", b"card b");
    write(&day, "notes.txt", b"day notes");

    seal(&day.join("A001"), &["xxh64"], ProcessType::Transfer, &[]).unwrap();
    seal(&day.join("B001"), &["md5"], ProcessType::Transfer, &[]).unwrap();
    let parent = seal(&day, &["xxh64"], ProcessType::InPlace, &[]).unwrap();

    let list = parse_hashlist(&fs::read(&parent).unwrap()).unwrap();
    let paths: Vec<_> = list.hashes.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["notes.txt"]);
    assert_eq!(list.references.len(), 2);
    assert!(list.references[0]
        .path
        .starts_with("A001/ascmhl/0001_A001_"));

    let report = verify(&day, &VerifyOptions::default(), hasher).unwrap();
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.histories, vec!["", "A001", "B001"]);
    assert_eq!(
        report.verified,
        vec!["A001/Clips/C001.mov", "B001/Clips/C001.mov", "notes.txt"]
    );

    // Corruption inside a child is reported with the full path.
    write(&day, "B001/Clips/C001.mov", b"card X");
    let report = verify(&day, &VerifyOptions::default(), hasher).unwrap();
    assert_eq!(report.hash_mismatches[0].path, "B001/Clips/C001.mov");
    write(&day, "B001/Clips/C001.mov", b"card b");

    // A new child generation is fine; altering the referenced one is not.
    let a_hist = History::open(day.join("A001")).unwrap();
    let referenced = a_hist
        .ascmhl_dir()
        .join(&a_hist.latest().unwrap().file_name);
    seal(&day.join("A001"), &["xxh64"], ProcessType::InPlace, &[]).unwrap();
    assert!(verify(&day, &VerifyOptions::default(), hasher)
        .unwrap()
        .is_ok());
    fs::remove_file(&referenced).unwrap();
    let report = verify(&day, &VerifyOptions::default(), hasher).unwrap();
    assert!(report
        .reference_issues
        .iter()
        .any(|r| matches!(r, ReferenceIssue::Missing { .. })));
    assert!(report
        .chain_issues
        .iter()
        .any(|i| i.history == "A001" && matches!(i.issue, ChainIssue::MissingGeneration { .. })));
}

#[test]
fn paths_are_slash_separated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("WIN");
    // Built from native components: `\` on Windows, `/` elsewhere.
    let native = Path::new("Clips").join("Day 1").join("C001 é.mov");
    write(&root, "Clips/Day 1/C001 é.mov", b"x");
    let gen = seal(&root, &["xxh64"], ProcessType::InPlace, &[]).unwrap();
    let text = fs::read_to_string(&gen).unwrap();
    assert!(text.contains(">Clips/Day 1/C001 é.mov</path>"), "{text}");
    assert!(!text.contains('\\'));
    assert_eq!(mhl_path(&native).unwrap(), "Clips/Day 1/C001 é.mov");
    #[cfg(windows)]
    {
        assert_eq!(
            mhl_path(Path::new(r"Clips\Day 1\x.mov")).unwrap(),
            "Clips/Day 1/x.mov"
        );
        assert_eq!(
            mhl_path(Path::new("Clips/Day 1\\x.mov")).unwrap(),
            "Clips/Day 1/x.mov"
        );
    }
    // Reading back maps to a native path that exists.
    let list = parse_hashlist(text.as_bytes()).unwrap();
    assert!(local_path(&root, &list.hashes[0].path).unwrap().is_file());
    assert!(verify(&root, &VerifyOptions::default(), hasher)
        .unwrap()
        .is_ok());
}

#[test]
fn rejects_unknown_formats_and_bad_xml() {
    let mut list = sample_list();
    list.hashes[0].hashes.push(HashValue::new("sha256", "00"));
    assert!(matches!(
        write_hashlist(&list),
        Err(Error::UnsupportedHashFormat(_))
    ));

    assert!(parse_hashlist(b"").is_err());
    assert!(parse_hashlist(b"<hashlist>").is_err());
    assert!(parse_hashlist(b"<other/>").is_err());
    assert!(parse_chain(b"<hashlist/>").is_err());
    let doctype = b"<?xml version=\"1.0\"?><!DOCTYPE x [<!ENTITY a \"b\">]><hashlist/>";
    assert!(parse_hashlist(doctype).is_err());
}

#[test]
fn no_history_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(matches!(
        verify_structure(tmp.path(), &VerifyOptions::default()),
        Err(Error::NoHistory(_))
    ));
}

#[test]
fn reads_copied_fixture_after_append() {
    // Wrangle appends a generation to an ascmhl-written history.
    let tmp = tempfile::tempdir().unwrap();
    let day = tmp.path().join("Day");
    copy_dir(&fixture("Day"), &day);
    let gen = seal(
        &day.join("A001"),
        &["xxh64", "md5"],
        ProcessType::InPlace,
        &[],
    )
    .unwrap();
    assert!(gen
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("0003_A001_"));
    let list = parse_hashlist(&fs::read(&gen).unwrap()).unwrap();
    assert!(list.hashes.iter().all(|m| m
        .hashes
        .iter()
        .all(|h| h.action == Some(HashAction::Verified))));
    assert!(verify(&day, &VerifyOptions::default(), hasher)
        .unwrap()
        .is_ok());
}

/// Cheap stand-in for the cargo-fuzz target on stable: mutate the fixtures
/// and check the parse → write → parse property the fuzz target asserts.
#[test]
fn mutated_inputs_round_trip_or_fail_cleanly() {
    let day = fixture("Day");
    let seeds = [
        fs::read(local_path(&day, "ascmhl/0001_Day_2026-12-03_124035Z.mhl").unwrap()).unwrap(),
        fs::read(local_path(&day, "A001/ascmhl/0001_A001_2026-12-03_124034Z.mhl").unwrap())
            .unwrap(),
        fs::read(local_path(&day, "ascmhl/ascmhl_chain.xml").unwrap()).unwrap(),
    ];
    let alphabet = b"<>/&;\"'= \r\n\t0123456789:+-.TZacmhx#\x00\xff";
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for i in 0..20_000 {
        let mut data = seeds[i % seeds.len()].clone();
        for _ in 0..(1 + next() % 4) {
            let pos = (next() as usize) % data.len();
            match next() % 3 {
                0 => data[pos] = alphabet[(next() as usize) % alphabet.len()],
                1 => {
                    data.remove(pos);
                }
                _ => data.insert(pos, alphabet[(next() as usize) % alphabet.len()]),
            }
        }
        if let Ok(list) = parse_hashlist(&data) {
            if let Ok(bytes) = write_hashlist(&list) {
                let again = parse_hashlist(&bytes).unwrap_or_else(|e| {
                    panic!("re-parse failed: {e}\n{}", String::from_utf8_lossy(&bytes))
                });
                assert_eq!(write_hashlist(&again).unwrap(), bytes);
            }
        }
        if let Ok(chain) = parse_chain(&data) {
            if let Ok(bytes) = write_chain(&chain) {
                assert_eq!(parse_chain(&bytes).unwrap(), chain);
            }
        }
    }
}

/// Every recorded format is checked, not only the first: a file whose MD5
/// no longer matches is a mismatch even when its xxHash still matches.
#[test]
fn verify_checks_every_recorded_format() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("A001");
    write(&root, "Clips/C001.mov", b"clip one");
    seal(&root, &["xxh64", "md5"], ProcessType::Transfer, &[]).unwrap();
    let wrong_md5 = |p: &Path, f: &str| -> std::io::Result<Option<String>> {
        Ok(match f {
            "md5" => Some("00000000000000000000000000000000".into()),
            _ => hasher(p, f)?,
        })
    };
    let report = verify(&root, &VerifyOptions::default(), wrong_md5).unwrap();
    assert_eq!(report.hash_mismatches.len(), 1, "{report}");
    assert_eq!(report.hash_mismatches[0].format, "md5");
    assert!(report.verified.is_empty());
}
