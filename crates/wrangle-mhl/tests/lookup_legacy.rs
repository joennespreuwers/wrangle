mod common;

use common::{fixture, hasher, seal, write};
use std::fs;
use std::time::Instant;
use wrangle_mhl::legacy::*;
use wrangle_mhl::*;

fn ts(s: &str) -> Timestamp {
    chrono::DateTime::parse_from_rfc3339(s).unwrap()
}

#[test]
fn recorded_hashes_across_generations() {
    let day = fixture("Day");
    let recs = lookup_recorded_hashes(&day, "A001/a.txt").unwrap();
    let summary: Vec<_> = recs
        .iter()
        .map(|r| (r.generation, r.format.as_str(), r.action, r.is_original))
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, "md5", Some(HashAction::Original), true),
            (1, "xxh64", Some(HashAction::Original), true),
            (2, "xxh64", Some(HashAction::Verified), false),
        ]
    );
    assert!(recs.iter().all(|r| r.size == Some(6) && r.path == "a.txt"));
    assert!(recs[0].last_modification_date.is_some());
    assert!(recs[0].generation_file.starts_with("0001_A001_"));
    assert_eq!(
        locate_history(&day, "A001/sub/b.txt").unwrap().1,
        "sub/b.txt"
    );
    assert_eq!(locate_history(&day, "top.txt").unwrap().1, "top.txt");
    assert!(lookup_recorded_hashes(&day, "nope.txt").unwrap().is_empty());
}

#[test]
fn verified_and_failed_actions_and_renames() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("CARD");
    write(&root, "C001.mov", b"one");
    seal(&root, &["xxh64"], ProcessType::Transfer, &[]).unwrap();

    // Second generation adds md5 to a known file: xxh64 verified, md5 is a
    // new format for a known file and is recorded as verified.
    seal(&root, &["xxh64", "md5"], ProcessType::InPlace, &[]).unwrap();
    let h = History::open(&root).unwrap();
    let recs = h.recorded_hashes("C001.mov");
    let actions: Vec<_> = recs
        .iter()
        .map(|r| (r.generation, r.format.as_str(), r.action, r.is_original))
        .collect();
    assert_eq!(
        actions,
        vec![
            (1, "xxh64", Some(HashAction::Original), true),
            (2, "md5", Some(HashAction::Verified), false),
            (2, "xxh64", Some(HashAction::Verified), false),
        ]
    );

    // A changed file gets "failed" against the original.
    write(&root, "C001.mov", b"two");
    let value = hasher(&local_path(&root, "C001.mov").unwrap(), "xxh64")
        .unwrap()
        .unwrap();
    assert_eq!(h.classify("C001.mov", "xxh64", &value), HashAction::Failed);

    // A rename recorded with previousPath keeps the history reachable from
    // both names, and the old name is no longer expected on disk.
    write(&root, "C001.mov", b"one");
    fs::rename(root.join("C001.mov"), root.join("A001C001.mov")).unwrap();
    let mut h = History::open(&root).unwrap();
    let mut list = HashList::new(CreatorInfo::wrangle("t"), ProcessType::InPlace);
    let v = hasher(&root.join("A001C001.mov"), "xxh64")
        .unwrap()
        .unwrap();
    let mut m = MediaHash::file(
        "A001C001.mov",
        3,
        None,
        vec![HashValue::new("xxh64", &v).with_action(h.classify("C001.mov", "xxh64", &v))],
    )
    .unwrap();
    m.previous_path = Some("C001.mov".into());
    list.hashes.push(m);
    h.write_generation(list).unwrap();
    let recs = h.recorded_hashes("A001C001.mov");
    assert_eq!(recs.len(), 4);
    assert!(recs[0].is_original && recs[0].path == "C001.mov");
    assert_eq!(recs[3].action, Some(HashAction::Verified));
    assert_eq!(h.recorded_paths(), vec!["A001C001.mov"]);
    assert!(verify(&root, &VerifyOptions::default(), hasher)
        .unwrap()
        .is_ok());
}

#[test]
fn comment_is_written_and_read() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("CARD");
    write(&root, "a.bin", b"a");
    let mut h = History::open(&root).unwrap();
    let mode = "source+dest: copy-stream hash confirmed by an independent second source read";
    let mut list = HashList::new(
        CreatorInfo::wrangle("t").with_comment(mode),
        ProcessType::Transfer,
    );
    list.hashes.push(
        MediaHash::file(
            "a.bin",
            1,
            None,
            vec![HashValue::new("xxh64", "d24ec4f1a98c6e5b").with_action(HashAction::Original)],
        )
        .unwrap(),
    );
    h.write_generation(list).unwrap();
    let h = History::open(&root).unwrap();
    assert_eq!(
        h.latest()
            .unwrap()
            .hash_list
            .creator_info
            .comment
            .as_deref(),
        Some(mode)
    );
}

#[test]
fn generation_writer_streams_and_cleans_up() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("CARD");
    fs::create_dir_all(&root).unwrap();
    let mut h = History::open(&root).unwrap();

    // Abandoned writer leaves no file behind.
    {
        let mut w = h
            .start_generation(HashList::new(
                CreatorInfo::wrangle("t"),
                ProcessType::InPlace,
            ))
            .unwrap();
        w.add(MediaHash::file("x", 1, None, vec![HashValue::new("md5", "00")]).unwrap())
            .unwrap();
    }
    let leftovers: Vec<_> = fs::read_dir(h.ascmhl_dir()).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // A writer started before another generation landed is refused.
    let stale = h
        .start_generation(HashList::new(
            CreatorInfo::wrangle("t"),
            ProcessType::InPlace,
        ))
        .unwrap();
    let mut first = HashList::new(CreatorInfo::wrangle("t"), ProcessType::InPlace);
    first.creator_info.creation_date = ts("2020-01-01T00:00:00+00:00");
    h.write_generation(first).unwrap();
    assert!(matches!(
        stale.finish(&mut h),
        Err(Error::StaleGeneration(1))
    ));

    // Bad entries are rejected without corrupting the stream.
    let mut w = h
        .start_generation(HashList::new(
            CreatorInfo::wrangle("t"),
            ProcessType::InPlace,
        ))
        .unwrap();
    assert!(w
        .add(MediaHash::file("bad", 1, None, vec![HashValue::new("sha256", "00")]).unwrap())
        .is_err());
    w.add(
        MediaHash::file(
            "good",
            1,
            None,
            vec![HashValue::new("md5", "00").with_action(HashAction::Original)],
        )
        .unwrap(),
    )
    .unwrap();
    let path = w.finish(&mut h).unwrap();
    let list = parse_hashlist(&fs::read(path).unwrap()).unwrap();
    assert_eq!(list.hashes.len(), 1);
    assert!(History::open(&root).unwrap().chain_issues().is_empty());
}

/// 100,000 records streamed into one generation, read back, and looked up.
/// No media files are involved, so this runs on every `cargo test`.
#[test]
fn scale_100k_records() {
    const N: usize = 100_000;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("BIG");
    fs::create_dir_all(&root).unwrap();
    let mut h = History::open(&root).unwrap();
    let t = Instant::now();
    let mut w = h
        .start_generation(HashList::new(
            CreatorInfo::wrangle("t"),
            ProcessType::Transfer,
        ))
        .unwrap();
    for i in 0..N {
        let path = format!("Clips/{:03}/C{i:06}.mov", i % 1000);
        w.add(MediaHash {
            path,
            is_directory: false,
            size: Some(i as u64),
            creation_date: None,
            last_modification_date: Some(ts("2026-12-01T09:00:00+01:00")),
            hashes: vec![HashValue::new("xxh64", format!("{i:016x}"))
                .with_action(HashAction::Original)
                .with_hash_date(ts("2026-12-01T09:00:00.5+01:00"))],
            previous_path: None,
        })
        .unwrap();
    }
    let file = w.finish(&mut h).unwrap();
    let write_time = t.elapsed();

    let t = Instant::now();
    let h = History::open(&root).unwrap();
    let read_time = t.elapsed();
    assert!(h.chain_issues().is_empty());
    assert_eq!(h.recorded_paths().len(), N);

    let t = Instant::now();
    for i in (0..N).step_by(7) {
        let path = format!("Clips/{:03}/C{i:06}.mov", i % 1000);
        let recs = h.recorded_hashes(&path);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].value, format!("{i:016x}"));
        assert_eq!(
            h.classify(&path, "xxh64", &recs[0].value),
            HashAction::Verified
        );
    }
    let lookup_time = t.elapsed();
    let size = fs::metadata(&file).unwrap().len();
    eprintln!(
        "100k records: write {write_time:?}, open {read_time:?}, lookups {lookup_time:?}, {size} bytes"
    );
    // Generous bounds for debug builds on slow CI machines.
    assert!(write_time.as_secs() < 60 && read_time.as_secs() < 60 && lookup_time.as_secs() < 60);
}

/// 100,000 real (empty) files written, sealed and verified. Slow on some
/// file systems, so it runs in the MHL interop workflow:
/// `cargo test -p wrangle-mhl --release -- --ignored scale_100k_files`
#[test]
#[ignore]
fn scale_100k_files() {
    const N: usize = 100_000;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("BIG");
    let t = Instant::now();
    for d in 0..100 {
        let dir = root.join(format!("D{d:03}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..N / 100 {
            fs::write(dir.join(format!("F{f:04}.bin")), b"").unwrap();
        }
    }
    let create_time = t.elapsed();
    let t = Instant::now();
    seal(&root, &["xxh64"], ProcessType::Transfer, &[]).unwrap();
    let seal_time = t.elapsed();
    let t = Instant::now();
    let report = verify(&root, &VerifyOptions::default(), hasher).unwrap();
    let verify_time = t.elapsed();
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.verified.len(), N);
    eprintln!("100k files: create {create_time:?}, seal {seal_time:?}, verify {verify_time:?}");
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let hwm = status
            .lines()
            .find(|l| l.starts_with("VmHWM"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|k| k.parse::<u64>().ok())
            .unwrap();
        eprintln!("peak RSS {} MiB", hwm / 1024);
        assert!(hwm < 1024 * 1024, "peak RSS {hwm} KiB");
    }
}

fn legacy_creator() -> LegacyCreatorInfo {
    LegacyCreatorInfo {
        name: Some("Ana DIT".into()),
        username: "ana".into(),
        hostname: "dit-cart.local".into(),
        tool: "Wrangle ver. 0.1.0".into(),
        source: Some("A001 (card serial 1234)".into()),
        start_date: Some(ts("2026-12-03T14:05:00+01:00")),
        finish_date: Some(ts("2026-12-03T14:07:30+01:00")),
        log: Some("Verification: source+dest\nodd ]]> text".into()),
    }
}

fn legacy_entries() -> Vec<MediaHash> {
    vec![
        MediaHash {
            path: "Clips/A001C001.mov".into(),
            is_directory: false,
            size: Some(1024),
            creation_date: None,
            last_modification_date: Some(ts("2026-12-03T10:00:00+01:00")),
            hashes: vec![
                HashValue::new("xxh64", "71d2dfb69f566eaa")
                    .with_hash_date(ts("2026-12-03T14:06:00.25+01:00")),
                HashValue::new("md5", "591785b794601e212b260e25925636fd"),
                HashValue::new("xxh128", "00112233445566778899aabbccddeeff"),
            ],
            previous_path: None,
        },
        MediaHash {
            path: "Clips".into(),
            is_directory: true,
            size: None,
            creation_date: None,
            last_modification_date: None,
            hashes: vec![],
            previous_path: None,
        },
        MediaHash {
            path: "R&D <1>.txt".into(),
            is_directory: false,
            size: Some(0),
            creation_date: Some(ts("2026-12-02T08:00:00Z")),
            last_modification_date: Some(ts("2026-12-02T08:00:00Z")),
            hashes: vec![HashValue::new(
                "sha1",
                "da39a3ee5e6b4b0d3255bfef95601890afd80709",
            )],
            previous_path: None,
        },
    ]
}

/// Golden output in the reference mhl-tool layout (MHL 1.1).
#[test]
fn legacy_export_layout() {
    let bytes = write_legacy(&legacy_creator(), &legacy_entries()).unwrap();
    let expected = r#"<?xml version="1.0" encoding="UTF-8"?>
<hashlist version="1.1">

  <creatorinfo>
    <name>Ana DIT</name>
    <username>ana</username>
    <hostname>dit-cart.local</hostname>
    <tool>Wrangle ver. 0.1.0</tool>
    <source>A001 (card serial 1234)</source>
    <startdate>2026-12-03T13:05:00Z</startdate>
    <finishdate>2026-12-03T13:07:30Z</finishdate>
    <log><![CDATA[Verification: source+dest
odd ]]]]><![CDATA[> text]]>
    </log>
  </creatorinfo>

  <hash>
    <file>Clips/A001C001.mov</file>
    <size>1024</size>
    <lastmodificationdate>2026-12-03T09:00:00Z</lastmodificationdate>
    <xxhash64be>71d2dfb69f566eaa</xxhash64be>
    <md5>591785b794601e212b260e25925636fd</md5>
    <hashdate>2026-12-03T13:06:00Z</hashdate>
  </hash>

  <hash>
    <file>R&amp;D &lt;1&gt;.txt</file>
    <size>0</size>
    <creationdate>2026-12-02T08:00:00Z</creationdate>
    <lastmodificationdate>2026-12-02T08:00:00Z</lastmodificationdate>
    <sha1>da39a3ee5e6b4b0d3255bfef95601890afd80709</sha1>
    <hashdate>2026-12-03T13:07:30Z</hashdate>
  </hash>

</hashlist>
"#;
    assert_eq!(String::from_utf8(bytes).unwrap(), expected);
}

#[test]
fn legacy_round_trip_and_file_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("A001");
    fs::create_dir_all(&dir).unwrap();
    let path = write_legacy_file(&dir, &legacy_creator(), &legacy_entries()).unwrap();
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        "A001_2026-12-03_130500.mhl"
    );
    let parsed = parse_legacy(std::io::BufReader::new(fs::File::open(&path).unwrap())).unwrap();
    assert_eq!(parsed.version, "1.1");
    assert_eq!(parsed.creator_info, legacy_creator());
    assert_eq!(parsed.hashes.len(), 2);
    let first = &parsed.hashes[0];
    assert_eq!(first.path, "Clips/A001C001.mov");
    let formats: Vec<_> = first
        .hashes
        .iter()
        .map(|h| (h.format.as_str(), h.value.as_str()))
        .collect();
    assert_eq!(
        formats,
        vec![
            ("xxh64", "71d2dfb69f566eaa"),
            ("md5", "591785b794601e212b260e25925636fd")
        ]
    );
    assert_eq!(first.hashes[0].hash_date, Some(ts("2026-12-03T13:06:00Z")));
    assert_eq!(parsed.hashes[1].path, "R&D <1>.txt");
    assert!(write_legacy_file(&dir, &legacy_creator(), &legacy_entries()).is_err());
    let spec = IgnoreSpec::new([ignore_pattern("A001")]).unwrap();
    assert!(spec.is_ignored("A001_2026-12-03_130500.mhl", false));
    assert!(!spec.is_ignored("A001_notes.mhl", false));
}

#[test]
fn legacy_reads_older_variants() {
    // MHL 1.0 style from the reference tool (dates with dashes, attributes
    // on hash elements) and the deprecated little-endian xxhash64 / 32-bit
    // decimal xxhash elements.
    let doc = br#"<?xml version="1.0" encoding="UTF-8"?>
<hashlist version="1.0">
  <creatorinfo>
    <username>anna</username>
    <hostname>ubuntu-12</hostname>
    <tool>mhlcreate v0.0</tool>
    <startdate>2012-12-01 18-34-54</startdate>
    <finishdate>2012-12-01 18:34:55</finishdate>
  </creatorinfo>
  <hash>
    <file>a.txt</file>
    <size>277</size>
    <lastmodificationdate>2012-11-19 18-36-14</lastmodificationdate>
    <md5 bit="128" encoding="hex">D29593E2CF81C621FB3C4089F9BBDE4A</md5>
    <xxhash64>aa6e569fb6dfd271</xxhash64>
    <xxhash>123456789</xxhash>
    <null/>
    <hashdate>2012-12-01 18-34-54</hashdate>
  </hash>
</hashlist>
"#;
    let parsed = parse_legacy(&doc[..]).unwrap();
    assert_eq!(parsed.version, "1.0");
    assert_eq!(
        parsed.creator_info.start_date,
        Some(ts("2012-12-01T18:34:54Z"))
    );
    assert_eq!(
        parsed.creator_info.finish_date,
        Some(ts("2012-12-01T18:34:55Z"))
    );
    let h = &parsed.hashes[0];
    let formats: Vec<_> = h
        .hashes
        .iter()
        .map(|h| (h.format.as_str(), h.value.as_str()))
        .collect();
    assert_eq!(
        formats,
        vec![
            ("md5", "d29593e2cf81c621fb3c4089f9bbde4a"),
            ("xxh64", "71d2dfb69f566eaa"),
            ("xxh32", "075bcd15"),
        ]
    );
    assert_eq!(h.last_modification_date, Some(ts("2012-11-19T18:36:14Z")));
}

#[test]
fn legacy_rejects_unrepresentable_entries() {
    let only_xxh128 = MediaHash::file("a", 1, None, vec![HashValue::new("xxh128", "00")]).unwrap();
    assert!(matches!(
        write_legacy(&legacy_creator(), [&only_xxh128]),
        Err(Error::UnsupportedHashFormat(_))
    ));
    let mut no_start = legacy_creator();
    no_start.start_date = None;
    assert!(write_legacy(&no_start, []).is_err());
    let bad = MediaHash {
        path: "../escape".into(),
        ..only_xxh128
    };
    assert!(write_legacy(&legacy_creator(), [&bad]).is_err());
}
