//! A journal written by an earlier Wrangle (schema v3, before merge mode)
//! opens, migrates, and keeps its jobs resumable.

use std::fs;
use wrangle_core::journal::Journal;
use wrangle_core::{JobSpec, Outcome, RunOptions};

#[test]
fn v3_journal_migrates_with_its_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("A001");
    let dest = dir.path().join("SSD");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir(&dest).unwrap();
    fs::write(src.join("A001C001.MOV"), vec![1u8; 50_000]).unwrap();
    let db = dir.path().join("j/wrangle.db");

    let id = {
        let mut j = Journal::open(&db).unwrap();
        let mut spec = JobSpec::new(&src, vec![dest.clone()]);
        spec.min_copies = 1;
        wrangle_core::start(&spec, &mut j, &RunOptions::default(), &mut |_| {})
            .unwrap()
            .job_id
    };
    // Turn it back into a v3 journal: no `preexisting` column. Paused, so it
    // can be resumed (a finished job can't).
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "ALTER TABLE file_dest DROP COLUMN preexisting; \
             ALTER TABLE jobs DROP COLUMN report_json; PRAGMA user_version = 3; \
             UPDATE jobs SET phase = 'paused';",
        )
        .unwrap();
    }

    let mut j = Journal::open(&db).unwrap();
    let data = j.load(&id).unwrap().expect("job survives the migration");
    assert!(data.files[0].dests.iter().all(|d| !d.preexisting));
    assert!(
        j.report(&id).unwrap().is_none(),
        "no report stored before v5"
    );
    let r = wrangle_core::resume(&id, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
    let stored = j.report(&id).unwrap().expect("report stored after the run");
    assert_eq!(stored.outcome, Outcome::Verified);
    assert_eq!(stored.files.len(), r.files.len());
}

#[test]
fn reports_cards_and_interrupted_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("A002");
    let (d1, d2) = (dir.path().join("D1"), dir.path().join("D2"));
    fs::create_dir_all(&src).unwrap();
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    fs::write(src.join("A002C001.MOV"), vec![2u8; 30_000]).unwrap();
    let mut j = Journal::in_memory().unwrap();
    let opts = RunOptions {
        job_id: Some("fixed-id".into()),
        ..RunOptions::default()
    };
    let r1 =
        wrangle_core::start(&JobSpec::new(&src, vec![d1]), &mut j, &opts, &mut |_| {}).unwrap();
    assert_eq!(r1.job_id, "fixed-id");
    let r2 = wrangle_core::start(
        &JobSpec::new(&src, vec![d2]),
        &mut j,
        &RunOptions::default(),
        &mut |_| {},
    )
    .unwrap();
    let cards = j.cards(0, 10).unwrap();
    assert_eq!(cards.len(), 1, "same contents: one card");
    assert_eq!(cards[0].jobs.len(), 2);
    assert_eq!(cards[0].job_id, r2.job_id);
    assert!(cards[0].safe_to_format.is_some());

    j.set_phase(&r2.job_id, wrangle_core::journal::JobPhase::Running, None)
        .unwrap();
    assert_eq!(
        j.interrupt_running("daemon stopped").unwrap(),
        vec![r2.job_id.clone()]
    );
    let s = j.list_jobs(5).unwrap();
    let row = s.iter().find(|x| x.id == r2.job_id).unwrap();
    assert_eq!(row.phase, "paused");
    assert_eq!(row.reason.as_deref(), Some("daemon stopped"));
}
