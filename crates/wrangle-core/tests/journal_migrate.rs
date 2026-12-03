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
    // Turn it back into a v3 journal: no `preexisting` column.
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("ALTER TABLE file_dest DROP COLUMN preexisting; PRAGMA user_version = 3;")
            .unwrap();
    }

    let mut j = Journal::open(&db).unwrap();
    let data = j.load(&id).unwrap().expect("job survives the migration");
    assert!(data.files[0].dests.iter().all(|d| !d.preexisting));
    let r = wrangle_core::resume(&id, &mut j, &RunOptions::default(), &mut |_| {}).unwrap();
    assert_eq!(r.outcome, Outcome::Verified);
}
