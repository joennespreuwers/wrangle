//! Review (Jonas, daemon/API/concurrency): reproductions of the findings,
//! kept as regression tests. Each states the behaviour the daemon must have.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};
use wrangle_api::client::{Client, ClientError};
use wrangle_api::endpoint::Endpoint;
use wrangle_api::*;

struct Env {
    _dir: tempfile::TempDir,
    base: PathBuf,
    ep: Endpoint,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let ep = Endpoint::for_data_dir(base.join("home"));
    Env {
        _dir: dir,
        base,
        ep,
    }
}

fn daemon(e: &Env) -> wrangled::Running {
    let mut c = wrangled::Config::new(e.ep.clone());
    c.idle_exit = None;
    c.volume_poll = None;
    wrangled::start(c).unwrap()
}

fn card(base: &Path, name: &str, files: usize, size: usize, salt: usize) -> PathBuf {
    let src = base.join(name);
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    for i in 0..files {
        let data: Vec<u8> = (0..size)
            .map(|b| ((b * 7 + i * 13 + salt) % 251) as u8)
            .collect();
        fs::write(src.join(format!("CLIPS/C{i:03}.MOV")), data).unwrap();
    }
    src
}

fn request(src: &Path, dest: &Path) -> OffloadRequest {
    fs::create_dir_all(dest).unwrap();
    OffloadRequest {
        source: src.to_path_buf(),
        destinations: vec![PresetDest::Path(dest.to_path_buf())],
        copies: Some(1),
        reports: Some(Vec::new()),
        ..Default::default()
    }
}

fn client(e: &Env) -> Client {
    Client::connect(&e.ep, "review").unwrap()
}

fn wait_idle(c: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s: DaemonStatus = c.call(method::DAEMON_STATUS, &Empty {}).unwrap();
        if s.active_jobs.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "jobs never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn get(c: &mut Client, id: &str) -> JobDetail {
    c.call(method::JOB_GET, &JobRef { job_id: id.into() })
        .unwrap()
}

/// `subscribe {since_seq: u64::MAX}` overflows `since + 1` in bus.rs while
/// the bus mutex is held. In a debug build that panics, poisons the mutex,
/// and every later publish / status / unsubscribe panics too: the daemon
/// can no longer run a job. (Release builds wrap and are unaffected.)
#[test]
fn a_huge_since_seq_does_not_break_the_daemon() {
    let e = env();
    let _d = daemon(&e);
    let mut c = client(&e);
    let _ = c.call::<_, Subscribed>(
        method::SUBSCRIBE,
        &SubscribeParams {
            topics: vec![],
            job_id: None,
            since_seq: Some(u64::MAX),
        },
    );
    let mut c2 = client(&e);
    let s: Result<DaemonStatus, _> = c2.call(method::DAEMON_STATUS, &Empty {});
    assert!(s.is_ok(), "daemon.status after the bad subscribe: {s:?}");
    let src = card(&e.base, "A001", 2, 1000, 0);
    let r: Result<Started, _> = c2.call(method::JOB_START, &request(&src, &e.base.join("D")));
    assert!(r.is_ok(), "job.start after the bad subscribe: {r:?}");
}

/// `job.resume` on a job that already finished (verified) is accepted and
/// re-runs it. After the card was reused, that re-run fails and the job
/// that was verified now reports `state: error`, exit code 1.
#[test]
fn resuming_a_finished_job_is_refused() {
    let e = env();
    let _d = daemon(&e);
    let mut c = client(&e);
    let src = card(&e.base, "A002", 3, 4096, 0);
    let s: Started = c
        .call(method::JOB_START, &request(&src, &e.base.join("D")))
        .unwrap();
    wait_idle(&mut c);
    assert_eq!(get(&mut c, &s.job_id).state, JobState::Finished);
    // The card is formatted and reused.
    fs::write(src.join("CLIPS/NEW.MOV"), b"new clip").unwrap();
    let r: Result<Started, _> = c.call(
        method::JOB_RESUME,
        &JobRef {
            job_id: s.job_id.clone(),
        },
    );
    wait_idle(&mut c);
    let d = get(&mut c, &s.job_id);
    assert!(
        matches!(r, Err(ClientError::Rpc(_))),
        "resume of a finished job was accepted; job is now {:?} ({:?})",
        d.state,
        d.reason
    );
}

/// Two `job.start` calls for the same source, at the same time, from two
/// connections: `check_free_source` and the insert into `jobs` are not
/// atomic (daemon.rs `job_start`), so both can be accepted and run.
#[test]
fn concurrent_starts_of_one_source_admit_one_job() {
    let e = env();
    let _d = daemon(&e);
    let src = card(&e.base, "A003", 2, 2048, 0);
    const N: usize = 16;
    let mut clients: Vec<Client> = (0..N).map(|_| client(&e)).collect();
    for round in 0..60 {
        let barrier = Arc::new(Barrier::new(N));
        let reqs: Vec<OffloadRequest> = (0..N)
            .map(|i| request(&src, &e.base.join(format!("D{i}"))))
            .collect();
        let accepted: Vec<String> = std::thread::scope(|s| {
            let hs: Vec<_> = clients
                .iter_mut()
                .zip(&reqs)
                .map(|(c, r)| {
                    let b = Arc::clone(&barrier);
                    s.spawn(move || {
                        b.wait();
                        c.call::<_, Started>(method::JOB_START, r).ok()
                    })
                })
                .collect();
            hs.into_iter()
                .filter_map(|h| h.join().unwrap())
                .map(|s| s.job_id)
                .collect()
        });
        assert!(
            accepted.len() <= 1,
            "round {round}: one source started {} times: {accepted:?}",
            accepted.len()
        );
        wait_idle(&mut clients[0]);
    }
}

/// Two different cards offloaded to the same drive at the same moment: the
/// preflight write probe is named after the process id
/// (`.wrangle-probe-<pid>`), which every job in the daemon shares, so one
/// of them is refused with "destination is not writable: File exists".
#[test]
fn two_cards_to_one_drive_at_once_are_not_refused_as_unwritable() {
    let e = env();
    let _d = daemon(&e);
    let a = card(&e.base, "CARD_A", 2, 2048, 1);
    let b = card(&e.base.join("other"), "CARD_B", 2, 2048, 2);
    let mut ca = client(&e);
    let mut cb = client(&e);
    for round in 0..30 {
        let dest = e.base.join(format!("SHUTTLE{round}"));
        let (ra, rb) = (request(&a, &dest), request(&b, &dest));
        let barrier = Arc::new(Barrier::new(2));
        let ids: Vec<String> = std::thread::scope(|s| {
            let (b1, b2) = (Arc::clone(&barrier), Arc::clone(&barrier));
            let (ca, cb) = (&mut ca, &mut cb);
            let h1 = s.spawn(move || {
                b1.wait();
                ca.call::<_, Started>(method::JOB_START, &ra)
                    .unwrap()
                    .job_id
            });
            let h2 = s.spawn(move || {
                b2.wait();
                cb.call::<_, Started>(method::JOB_START, &rb)
                    .unwrap()
                    .job_id
            });
            vec![h1.join().unwrap(), h2.join().unwrap()]
        });
        wait_idle(&mut ca);
        for id in ids {
            let d = get(&mut ca, &id);
            assert!(
                d.state != JobState::Refused,
                "round {round}: {id} refused: {:?}",
                d.refusal
            );
        }
    }
}

/// `seq` restarts at 1 with every daemon process. A client that reconnects
/// to a restarted daemon with the `since_seq` it last saw gets
/// `missed: false` and silently skips the new daemon's first events.
#[test]
fn since_seq_from_a_previous_daemon_is_reported_as_missed() {
    let e = env();
    let src = card(&e.base, "A004", 2, 2048, 0);
    let last = {
        let d = daemon(&e);
        let mut c = client(&e);
        let _: Started = c
            .call(method::JOB_START, &request(&src, &e.base.join("D1")))
            .unwrap();
        wait_idle(&mut c);
        let s: DaemonStatus = c.call(method::DAEMON_STATUS, &Empty {}).unwrap();
        drop(c);
        d.stop(false);
        d.wait();
        s.last_seq
    };
    assert!(last > 3);
    let _d = daemon(&e);
    let mut c = client(&e);
    // The new daemon runs a job while our client is away.
    let _: Started = c
        .call(method::JOB_START, &request(&src, &e.base.join("D2")))
        .unwrap();
    wait_idle(&mut c);
    let s: Subscribed = c
        .call(
            method::SUBSCRIBE,
            &SubscribeParams {
                topics: vec![],
                job_id: None,
                since_seq: Some(last - 1),
            },
        )
        .unwrap();
    assert!(
        s.missed,
        "reconnect with since_seq {} after a restart: {s:?} (events 1..{} of the new daemon were skipped silently)",
        last - 1,
        last - 1
    );
}

#[test]
fn a_dropped_client_closes_its_connection() {
    let e = env();
    let _d = daemon(&e);
    let mut watcher = client(&e);
    drop(client(&e));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s: DaemonStatus = watcher.call(method::DAEMON_STATUS, &Empty {}).unwrap();
        if s.clients == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{} clients: a dropped Client kept its connection open",
            s.clients
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
