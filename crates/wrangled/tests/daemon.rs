//! The daemon end to end: a real daemon on a temporary data folder, real
//! clients over the local socket.

use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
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

fn config(e: &Env) -> wrangled::Config {
    let mut c = wrangled::Config::new(e.ep.clone());
    c.idle_exit = None;
    c.volume_poll = None;
    c
}

fn card(base: &Path, name: &str, files: usize, size: usize) -> PathBuf {
    let src = base.join(name);
    fs::create_dir_all(src.join("CLIPS")).unwrap();
    for i in 0..files {
        let data: Vec<u8> = (0..size).map(|b| ((b * 7 + i * 13) % 251) as u8).collect();
        fs::write(src.join(format!("CLIPS/{name}C{i:03}.MOV")), data).unwrap();
    }
    src
}

fn dests(base: &Path) -> Vec<PathBuf> {
    let v = vec![base.join("SSD_1"), base.join("SSD_2")];
    for d in &v {
        fs::create_dir_all(d).unwrap();
    }
    v
}

fn request(src: &Path, dests: &[PathBuf]) -> OffloadRequest {
    OffloadRequest {
        source: src.to_path_buf(),
        destinations: dests.iter().cloned().map(PresetDest::Path).collect(),
        copies: Some(1),
        ..Default::default()
    }
}

fn client(e: &Env) -> Client {
    Client::connect(&e.ep, "test").unwrap()
}

fn subscribe(c: &mut Client, job: Option<&str>, since: Option<u64>) -> Subscribed {
    c.call(
        method::SUBSCRIBE,
        &SubscribeParams {
            topics: vec![Topic::Jobs],
            job_id: job.map(String::from),
            since_seq: since,
        },
    )
    .unwrap()
}

/// Events until `job.finished` for `job`.
fn until_finished(c: &mut Client, job: &str) -> Vec<EventEnvelope> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut v = Vec::new();
    while Instant::now() < deadline {
        if let Some(e) = c.next_event(Some(Duration::from_millis(200))).unwrap() {
            let done = matches!(&e.event, Event::JobFinished { job_id, .. } if job_id == job);
            v.push(e);
            if done {
                return v;
            }
        }
    }
    panic!("no job.finished for {job}; got {v:#?}");
}

fn start(c: &mut Client, r: &OffloadRequest) -> String {
    let s: Started = c.call(method::JOB_START, r).unwrap();
    s.job_id
}

fn get(c: &mut Client, id: &str) -> JobDetail {
    c.call(method::JOB_GET, &JobRef { job_id: id.into() })
        .unwrap()
}

#[test]
fn offload_streams_events_to_every_subscriber() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let src = card(&e.base, "A001", 5, 300_000);
    let dst = dests(&e.base);
    let mut a = client(&e);
    let mut b = client(&e);
    subscribe(&mut a, None, None);
    subscribe(&mut b, None, None);
    let id = start(&mut a, &request(&src, &dst));
    let ea = until_finished(&mut a, &id);
    let eb = until_finished(&mut b, &id);
    let seqs = |v: &[EventEnvelope]| v.iter().map(|e| e.seq).collect::<Vec<_>>();
    assert_eq!(seqs(&ea), seqs(&eb), "both clients see the same stream");
    assert!(seqs(&ea).windows(2).all(|w| w[1] == w[0] + 1), "gap-free");
    assert!(matches!(
        ea[0].event,
        Event::JobState {
            state: JobState::Preparing,
            ..
        }
    ));
    assert!(ea
        .iter()
        .any(|e| matches!(e.event, Event::JobScanned { files: 5, .. })));
    // Temp folders share the source's drive: verified, but NOT SAFE.
    assert!(ea.iter().any(|e| matches!(
        &e.event,
        Event::CardNotSafe { verdict, .. } if !verdict.reasons.is_empty()
    )));
    match &ea.last().unwrap().event {
        Event::JobFinished {
            outcome, exit_code, ..
        } => {
            assert_eq!(*outcome, Some(Outcome::Verified));
            assert_eq!(*exit_code, 0);
        }
        x => panic!("{x:?}"),
    }
    let detail = get(&mut a, &id);
    assert_eq!(detail.state, JobState::Finished);
    let report = detail.report.expect("report");
    assert_eq!(report.outcome, Outcome::Verified);
    assert_eq!(report.files.len(), 5);
    assert!(detail.reports_written.iter().all(|w| w.error.is_none()));
    assert!(detail
        .reports_written
        .iter()
        .any(|w| w.path.starts_with(e.ep.reports_dir())));
    for dd in &dst {
        assert_eq!(fs::read_dir(dd.join("A001/CLIPS")).unwrap().count(), 5);
    }

    // A client that reconnects catches up from the ring buffer.
    let mut c = client(&e);
    let s = subscribe(&mut c, Some(&id), Some(0));
    assert!(!s.missed);
    let replay = until_finished(&mut c, &id);
    assert_eq!(seqs(&replay), seqs(&ea));

    // The job is in the list with its outcome.
    let list: Vec<JobInfo> = c.call(method::JOB_LIST, &ListParams::default()).unwrap();
    assert_eq!(list[0].job_id, id);
    assert_eq!(list[0].outcome, Some(Outcome::Verified));
    let cards: Vec<CardSummary> = c
        .call(method::CARD_LIST, &CardListParams::default())
        .unwrap();
    assert_eq!(cards.len(), 1);
    assert!(!cards[0].safe_to_format.as_ref().unwrap().safe);
    drop((a, b, c));
    d.stop(false);
    d.wait();
}

#[test]
fn pause_resume_and_a_client_that_goes_away() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let src = card(&e.base, "B001", 40, 200_000);
    let dst = dests(&e.base);
    let mut a = client(&e);
    subscribe(&mut a, None, None);
    let id = start(&mut a, &request(&src, &dst));
    let _: Empty = a
        .call(method::JOB_PAUSE, &JobRef { job_id: id.clone() })
        .unwrap();
    let ev = until_finished(&mut a, &id);
    match &ev.last().unwrap().event {
        Event::JobFinished {
            state, exit_code, ..
        } => {
            assert_eq!(*state, JobState::Paused);
            assert_eq!(*exit_code, 5);
        }
        x => panic!("{x:?}"),
    }
    assert_eq!(get(&mut a, &id).state, JobState::Paused);

    // Resume from one client, then hang up: the job keeps going.
    let _: Started = a
        .call(method::JOB_RESUME, &JobRef { job_id: id.clone() })
        .unwrap();
    drop(a);
    let mut b = client(&e);
    let deadline = Instant::now() + Duration::from_secs(60);
    let detail = loop {
        let dd = get(&mut b, &id);
        if dd.state == JobState::Finished {
            break dd;
        }
        assert!(Instant::now() < deadline, "{dd:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(detail.report.unwrap().outcome, Outcome::Verified);
    drop(b);
    d.stop(false);
    d.wait();
}

#[test]
fn refused_busy_and_bad_requests() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let src = card(&e.base, "C001", 60, 100_000);
    let dst = dests(&e.base);
    let mut a = client(&e);
    subscribe(&mut a, None, None);

    // Preflight refusal: a destination that doesn't exist.
    let missing = vec![e.base.join("NOPE")];
    let id = start(&mut a, &request(&src, &missing));
    let ev = until_finished(&mut a, &id);
    assert!(ev.iter().any(|x| matches!(
        &x.event,
        Event::JobState { state: JobState::Refused, refusal: Some(r), .. } if r.kind == "destination_missing"
    )));
    assert!(matches!(
        ev.last().unwrap().event,
        Event::JobFinished { exit_code: 4, .. }
    ));
    let plan: Plan = a.call(method::JOB_PLAN, &request(&src, &missing)).unwrap();
    assert_eq!(plan.refusal.unwrap().kind, "destination_missing");
    let plan: Plan = a.call(method::JOB_PLAN, &request(&src, &dst)).unwrap();
    assert!(plan.refusal.is_none());
    assert_eq!(plan.files, 60);
    assert_eq!(plan.roots.len(), 2);

    // One active job per source.
    let id = start(&mut a, &request(&src, &dst));
    match a.call::<_, Started>(method::JOB_START, &request(&src, &dst)) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::BUSY, "{r:?}"),
        x => panic!("{x:?}"),
    }
    // A daemon with a job running won't shut down unless forced.
    match a.call::<_, Empty>(method::DAEMON_SHUTDOWN, &ShutdownParams { force: false }) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::BUSY),
        x => panic!("{x:?}"),
    }
    let _: Empty = a
        .call(method::JOB_CANCEL, &JobRef { job_id: id.clone() })
        .unwrap();
    let ev = until_finished(&mut a, &id);
    assert!(matches!(
        ev.last().unwrap().event,
        Event::JobFinished {
            state: JobState::Cancelled,
            ..
        }
    ));
    match a.call::<_, Started>(method::JOB_RESUME, &JobRef { job_id: id }) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::CANNOT_RESUME),
        x => panic!("{x:?}"),
    }

    // Usage errors.
    let mut bad = request(&src, &dst);
    bad.path = Some("{production}".into());
    match a.call::<_, Started>(method::JOB_START, &bad) {
        Err(ClientError::Rpc(r)) => {
            assert_eq!(r.code, code::BAD_REQUEST);
            assert!(r.message.contains("--token production="), "{r:?}");
        }
        x => panic!("{x:?}"),
    }
    match a.call::<_, JobDetail>(method::JOB_GET, &JobRef { job_id: "x".into() }) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::NOT_FOUND),
        x => panic!("{x:?}"),
    }
    match a.call::<_, Empty>("no.such", &Empty {}) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::METHOD_NOT_FOUND),
        x => panic!("{x:?}"),
    }
    drop(a);
    d.stop(false);
    d.wait();
}

#[test]
fn handshake_is_required_and_versioned() {
    use interprocess::local_socket::{prelude::*, Stream};
    use std::io::{BufRead, BufReader, Write};
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let s = Stream::connect(e.ep.name().unwrap()).unwrap();
    let mut r = BufReader::new(&s);
    let mut ask = |v: serde_json::Value| {
        (&s).write_all(format!("{v}\n").as_bytes()).unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    let x = ask(json!({"jsonrpc":"2.0","id":1,"method":"job.list","params":{}}));
    assert_eq!(x["error"]["code"], code::VERSION_MISMATCH);
    let x = ask(
        json!({"jsonrpc":"2.0","id":2,"method":"api.hello","params":{"client":"old","api_version":"2.0.0"}}),
    );
    assert_eq!(x["error"]["code"], code::VERSION_MISMATCH);
    let x = ask(
        json!({"jsonrpc":"2.0","id":3,"method":"api.hello","params":{"client":"t","api_version":"1.4.0"}}),
    );
    assert_eq!(x["result"]["api_version"], API_VERSION);
    let x = ask(json!({"jsonrpc":"2.0","id":4,"method":"job.list","params":{}}));
    assert!(x["result"].is_array(), "{x}");
    let x = ask(serde_json::Value::String("garbage".into()));
    assert_eq!(x["error"]["code"], code::INVALID_REQUEST);
    drop(s);
    d.stop(false);
    d.wait();
}

#[test]
fn a_job_left_running_by_a_dead_daemon_is_paused_and_resumable() {
    let e = env();
    let src = card(&e.base, "D001", 3, 100_000);
    let dst = dests(&e.base);
    // Simulate a crash: a journal with a job still marked running.
    let id = {
        fs::create_dir_all(&e.ep.data_dir).unwrap();
        let mut j = wrangle_core::journal::Journal::open(&e.ep.journal()).unwrap();
        let ctl = wrangle_core::JobControl::new();
        ctl.pause();
        let opts = wrangle_core::RunOptions {
            control: ctl,
            ..Default::default()
        };
        let mut spec = wrangle_core::JobSpec::new(&src, dst.clone());
        spec.min_copies = 1;
        let r = wrangle_core::start(&spec, &mut j, &opts, &mut |_| {}).unwrap();
        j.set_phase(&r.job_id, wrangle_core::journal::JobPhase::Running, None)
            .unwrap();
        r.job_id
    };
    let d = wrangled::start(config(&e)).unwrap();
    let mut c = client(&e);
    let detail = get(&mut c, &id);
    assert_eq!(detail.state, JobState::Paused);
    assert!(detail.reason.unwrap().contains("interrupted"));
    subscribe(&mut c, Some(&id), None);
    let _: Started = c
        .call(method::JOB_RESUME, &JobRef { job_id: id.clone() })
        .unwrap();
    let ev = until_finished(&mut c, &id);
    assert!(ev
        .iter()
        .any(|x| matches!(x.event, Event::JobState { resumed: true, .. })));
    assert!(matches!(
        ev.last().unwrap().event,
        Event::JobFinished {
            outcome: Some(Outcome::Verified),
            ..
        }
    ));
    drop(c);
    d.stop(false);
    d.wait();
}

#[test]
fn second_daemon_and_idle_exit() {
    let e = env();
    let mut cfg = config(&e);
    cfg.idle_exit = Some(Duration::from_millis(300));
    let d = wrangled::start(cfg.clone()).unwrap();
    assert!(matches!(
        wrangled::start(cfg),
        Err(wrangled::StartError::AlreadyRunning)
    ));
    let t = Instant::now();
    d.wait();
    assert!(t.elapsed() < Duration::from_secs(10));
    assert!(matches!(
        Client::connect(&e.ep, "t"),
        Err(ClientError::NotRunning(_))
    ));
}

#[test]
fn presets_round_trip() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let mut c = client(&e);
    let mut p = Preset {
        name: Some("Feature".into()),
        ..Default::default()
    };
    p.path = Some("{production}/{camera}".into());
    p.destinations = vec![
        PresetDest::Path("/Volumes/RAID".into()),
        PresetDest::Volume(VolumeDest {
            volume: Some("SHUTTLE_1".into()),
            uuid: None,
            path: "Offloads".into(),
        }),
    ];
    p.tokens.insert("production".into(), "Night".into());
    p.camera_rules.push(CameraRule {
        pattern: r"^A\d{3}".into(),
        camera: "A".into(),
    });
    let _: Empty = c
        .call(
            method::PRESET_SAVE,
            &PresetSave {
                name: "feature".into(),
                preset: p.clone(),
            },
        )
        .unwrap();
    let list: Vec<PresetInfo> = c.call(method::PRESET_LIST, &Empty {}).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_name.as_deref(), Some("Feature"));
    let back: Preset = c
        .call(
            method::PRESET_GET,
            &PresetName {
                name: "feature".into(),
            },
        )
        .unwrap();
    assert_eq!(back.destinations, p.destinations);
    assert_eq!(back.tokens, p.tokens);
    match c.call::<_, Empty>(
        method::PRESET_SAVE,
        &PresetSave {
            name: "../x".into(),
            preset: p,
        },
    ) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::BAD_REQUEST),
        x => panic!("{x:?}"),
    }
    let _: Empty = c
        .call(
            method::PRESET_DELETE,
            &PresetName {
                name: "feature".into(),
            },
        )
        .unwrap();
    match c.call::<_, Preset>(
        method::PRESET_GET,
        &PresetName {
            name: "feature".into(),
        },
    ) {
        Err(ClientError::Rpc(r)) => assert_eq!(r.code, code::NOT_FOUND),
        x => panic!("{x:?}"),
    }
    drop(c);
    d.stop(false);
    d.wait();
}

#[test]
fn verify_task_checks_a_folder_against_its_mhl() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let src = card(&e.base, "E001", 3, 50_000);
    let dst = dests(&e.base);
    let mut c = client(&e);
    subscribe(&mut c, None, None);
    let id = start(&mut c, &request(&src, &dst));
    until_finished(&mut c, &id);
    let v: VerifyStarted = c
        .call(
            method::VERIFY_START,
            &VerifyParams {
                path: dst[0].join("E001"),
            },
        )
        .unwrap();
    let _: Subscribed = c
        .call(
            method::SUBSCRIBE,
            &SubscribeParams {
                topics: vec![Topic::Verify],
                job_id: Some(v.task_id.clone()),
                since_seq: Some(0),
            },
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ev = c.next_event(Some(Duration::from_millis(200))).unwrap();
        if let Some(EventEnvelope {
            event: Event::VerifyDone {
                state, exit_code, ..
            },
            ..
        }) = ev
        {
            assert_eq!(state, VerifyState::Ok);
            assert_eq!(exit_code, 0);
            break;
        }
        assert!(Instant::now() < deadline);
    }
    let t: VerifyTask = c
        .call(method::VERIFY_GET, &VerifyRef { task_id: v.task_id })
        .unwrap();
    assert_eq!(t.result.unwrap().verified, 3);
    drop(c);
    d.stop(false);
    d.wait();
}

/// Offloads a card with one 400 MiB clip, so verifying it takes a while,
/// and starts verifying the copy. `c` then gets the events of that task.
fn start_big_verify(e: &Env, c: &mut Client) -> VerifyStarted {
    let src = card(&e.base, "F001", 1, 1_000);
    fs::write(src.join("CLIPS/BIG.MOV"), vec![7u8; 400 << 20]).unwrap();
    let dst = dests(&e.base);
    subscribe(c, None, None);
    let id = start(c, &request(&src, &dst[..1]));
    until_finished(c, &id);
    let v: VerifyStarted = c
        .call(
            method::VERIFY_START,
            &VerifyParams {
                path: dst[0].join("F001"),
            },
        )
        .unwrap();
    let _: Subscribed = c
        .call(
            method::SUBSCRIBE,
            &SubscribeParams {
                topics: vec![Topic::Verify],
                job_id: Some(v.task_id.clone()),
                since_seq: Some(0),
            },
        )
        .unwrap();
    v
}

/// How the verify task ended, from its `verify.done`.
fn until_verified(c: &mut Client, task: &str) -> (VerifyState, i32) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(EventEnvelope {
            event:
                Event::VerifyDone {
                    task_id,
                    state,
                    exit_code,
                },
            ..
        }) = c.next_event(Some(Duration::from_millis(200))).unwrap()
        {
            assert_eq!(task_id, task);
            return (state, exit_code);
        }
        assert!(Instant::now() < deadline);
    }
}

#[test]
fn a_verify_can_be_cancelled() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let mut c = client(&e);
    let v = start_big_verify(&e, &mut c);
    let r = VerifyRef {
        task_id: v.task_id.clone(),
    };
    let _: Empty = c.call(method::VERIFY_CANCEL, &r).unwrap();
    assert_eq!(
        until_verified(&mut c, &v.task_id),
        (VerifyState::Cancelled, 5)
    );
    let t: VerifyTask = c.call(method::VERIFY_GET, &r).unwrap();
    assert!(t.result.is_none(), "no verdict on a folder half read");
    // Again: fine. One that doesn't exist: not found.
    let _: Empty = c.call(method::VERIFY_CANCEL, &r).unwrap();
    let no = VerifyRef {
        task_id: "verify-0-0".into(),
    };
    let x = c.call::<_, Empty>(method::VERIFY_CANCEL, &no).unwrap_err();
    assert!(matches!(x, ClientError::Rpc(x) if x.code == code::NOT_FOUND));
    // The daemon is free again: a plain shutdown is accepted.
    let _: Empty = c
        .call(method::DAEMON_SHUTDOWN, &ShutdownParams { force: false })
        .unwrap();
    drop(c);
    d.wait();
}

#[test]
fn forced_shutdown_stops_a_running_verify() {
    let e = env();
    let d = wrangled::start(config(&e)).unwrap();
    let mut c = client(&e);
    let v = start_big_verify(&e, &mut c);
    let refused = c
        .call::<_, Empty>(method::DAEMON_SHUTDOWN, &ShutdownParams { force: false })
        .unwrap_err();
    assert!(matches!(refused, ClientError::Rpc(e) if e.code == code::BUSY));
    let _: Empty = c
        .call(method::DAEMON_SHUTDOWN, &ShutdownParams { force: true })
        .unwrap();
    // Not `Ok` (it did not finish) and not `Mismatch` (nothing is wrong).
    assert_eq!(until_verified(&mut c, &v.task_id), (VerifyState::Error, 1));
    drop(c);
    d.wait();
}
