//! Reports land next to the card on every destination and in the library,
//! with problems first, and never inside the card folder (its MHL).

use std::fs;
use wrangle_core::journal::Journal;
use wrangle_core::{JobSpec, RunOptions};
use wrangle_report::{write_all, Format, Meta};

#[test]
fn reports_go_to_every_destination_and_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("B002");
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    fs::write(src.join("CLIPS/B002C001.MOV"), vec![1u8; 70_000]).unwrap();
    // A comma forces CSV quoting (`"` itself is not allowed on Windows;
    // its escaping is covered by the unit tests).
    fs::write(src.join("CLIPS/odd, name.wav"), vec![2u8; 10]).unwrap();
    let d1 = base.join("D1");
    let d2 = base.join("D2");
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    let mut spec = JobSpec::new(&src, vec![d1.clone(), d2.clone()]);
    spec.algos = vec![wrangle_hash::HashAlgo::Xxh64, wrangle_hash::HashAlgo::Md5];
    let mut j = Journal::in_memory().unwrap();
    let r = wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();

    let lib = base.join("library");
    let written = write_all(&r, &Format::ALL, Some(&lib), &Meta::current());
    assert_eq!(written.len(), 9, "3 formats x (2 destinations + library)");
    assert!(written.iter().all(|w| w.error.is_none()), "{written:?}");
    for dir in [d1.join("_reports"), d2.join("_reports"), lib.clone()] {
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 3, "{dir:?}: {names:?}");
        assert!(names.iter().all(|n| n.starts_with("B002_")));
    }
    // Nothing inside the card folder: its MHL must stay clean.
    let v = wrangle_core::verify_folder(&d1.join("B002"), |_| {}).unwrap();
    assert!(v.is_ok(), "{v}");

    let txt = fs::read_to_string(
        written
            .iter()
            .find(|w| w.path.extension().unwrap() == "txt")
            .unwrap()
            .path
            .clone(),
    )
    .unwrap();
    let verdict = txt.find("NOT SAFE TO FORMAT").expect("verdict");
    let files = txt.find("\nFILES").expect("file list");
    assert!(verdict < files, "verdict and problems come before details");
    assert!(txt.contains("md5:"));
    assert!(txt.contains("Wrangle ") && txt.contains("Machine") && txt.contains("OS "));

    let csv = fs::read_to_string(
        written
            .iter()
            .find(|w| w.path.extension().unwrap() == "csv")
            .unwrap()
            .path
            .clone(),
    )
    .unwrap();
    assert!(csv.starts_with("path,size_bytes,xxh64,md5,source_reread"));
    assert!(csv.contains("odd, name.wav\","), "{csv}");

    let json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            written
                .iter()
                .find(|w| w.path.extension().unwrap() == "json")
                .unwrap()
                .path
                .clone(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(json["report_format"], 1);
    assert_eq!(json["outcome"], "verified");
    assert!(json["meta"]["hostname"].is_string());
    assert!(json["finished_local"].as_str().unwrap().contains(':'));
}

#[test]
fn unreachable_target_is_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let src = base.join("C001");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.wav"), b"x").unwrap();
    let d1 = base.join("D1");
    fs::create_dir(&d1).unwrap();
    let mut j = Journal::in_memory().unwrap();
    let r = wrangle_core::start(
        &JobSpec::new(&src, vec![d1.clone()]),
        &mut j,
        &RunOptions::default(),
        &mut |_| {},
    )
    .unwrap();
    // The library path is a file: writing there fails, the rest succeeds.
    let lib = base.join("not-a-folder");
    fs::write(&lib, b"").unwrap();
    let w = write_all(&r, &[Format::Txt], Some(&lib), &Meta::current());
    assert_eq!(w.len(), 2);
    assert!(w[0].error.is_none());
    assert!(w[1].error.is_some());
}
