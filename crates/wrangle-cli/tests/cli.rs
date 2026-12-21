//! End to end: the real `wrangle` binary, which starts the real `wrangled`
//! on a private data folder (WRANGLE_HOME), exactly as a user's first run
//! does. Checks exit codes and `--json` output.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    _dir: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
}

impl Env {
    fn new() -> Env {
        // A short path: Unix socket paths are limited to ~104 bytes.
        let dir = tempfile::Builder::new()
            .prefix("wcli")
            .tempdir_in(short_tmp())
            .unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("h");
        Env {
            _dir: dir,
            base,
            home,
        }
    }

    fn wrangle(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wrangle"))
            .args(args)
            .env("WRANGLE_HOME", &self.home)
            .env("WRANGLED", env!("CARGO_BIN_EXE_wrangled"))
            .output()
            .unwrap()
    }

    /// Runs with --json and parses stdout.
    fn json(&self, args: &[&str]) -> (i32, Value) {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.wrangle(&a);
        let code = o.status.code().unwrap_or(-1);
        let out = String::from_utf8_lossy(&o.stdout);
        let v = serde_json::from_str(&out).unwrap_or_else(|e| {
            panic!(
                "{args:?} -> {code}: not JSON ({e}):\n{out}\nstderr:\n{}",
                String::from_utf8_lossy(&o.stderr)
            )
        });
        (code, v)
    }

    fn card(&self, name: &str, files: usize, size: usize) -> PathBuf {
        let p = self.base.join(name);
        std::fs::create_dir_all(p.join("CLIPS")).unwrap();
        for i in 0..files {
            let data: Vec<u8> = (0..size).map(|j| ((i * 31 + j * 7) % 251) as u8).collect();
            std::fs::write(p.join("CLIPS").join(format!("C{i:03}.MOV")), data).unwrap();
        }
        p
    }

    fn dest(&self, name: &str) -> PathBuf {
        let p = self.base.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // The daemon would otherwise idle on for ten minutes.
        let _ = self.wrangle(&["daemon", "stop", "--force"]);
    }
}

fn short_tmp() -> PathBuf {
    if cfg!(unix) && Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn offload_dry_run_refusal_and_usage_errors() {
    let e = Env::new();
    let src = e.card("A001", 3, 10_000);
    let (a, b) = (e.dest("a"), e.dest("b"));

    // Dry run: nothing written.
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&a), "-d", s(&b), "--dry-run"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "dry_run");
    assert_eq!(v["preview"]["files"], 3);
    assert!(!a.join("A001").exists());

    // A clean offload to two destinations: exit 0, the report on stdout.
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&a), "-d", s(&b)]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "verified");
    assert_eq!(v["destinations"].as_array().unwrap().len(), 2);
    assert!(a.join("A001/CLIPS/C000.MOV").is_file());
    assert!(a.join("_reports").is_dir());
    let job = v["job_id"].as_str().unwrap().to_string();

    // Preflight refusal: a destination that does not exist. Exit 4.
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&e.base.join("nope"))]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["outcome"], "preflight_refused");
    assert_eq!(v["kind"], "destination_missing");

    // Usage errors: exit 1.
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&a), "--token", "oops"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["outcome"], "usage_error");
    let (code, v) = e.json(&["offload", s(&src), "--preset", "No Such Preset"]);
    assert_eq!(code, 1, "{v}");

    // The job shows in status and the clip in the catalogue.
    let (code, v) = e.json(&["status"]);
    assert_eq!(code, 0);
    assert!(v.as_array().unwrap().iter().any(|j| j["job_id"] == job));
    let (code, v) = e.json(&["find", "C001"]);
    assert_eq!(code, 0);
    assert_eq!(v[0]["copies"].as_array().unwrap().len(), 2);

    // Re-check a destination against its MHL.
    let (code, v) = e.json(&["verify", s(&a.join("A001"))]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["ok"], true);
    std::fs::write(a.join("A001/CLIPS/C002.MOV"), b"tampered").unwrap();
    let (code, v) = e.json(&["verify", s(&a.join("A001"))]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["ok"], false);

    // The human output still ends with the verdict.
    let o = e.wrangle(&["offload", s(&src), "-d", s(&e.dest("c")), "--copies", "1"]);
    assert_eq!(o.status.code(), Some(0));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("SAFE TO FORMAT") || out.contains("NOT SAFE"),
        "{out}"
    );
}

#[test]
fn detach_pause_watch_and_resume() {
    let e = Env::new();
    let src = e.card("B001", 40, 200_000);
    let (a, b) = (e.dest("a"), e.dest("b"));
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&a), "-d", s(&b), "--detach"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "started");
    let job = v["job_id"].as_str().unwrap().to_string();

    let (code, v) = e.json(&["pause", &job]);
    assert_eq!(code, 0, "{v}");
    // Watching a paused job shows how it stopped: exit 5.
    let (code, v) = e.json(&["watch", &job]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v["outcome"], "paused");

    // A recording: event lines, then the job snapshot.
    let o = e.wrangle(&["watch", &job, "--raw"]);
    let out = String::from_utf8_lossy(&o.stdout);
    let last: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(last["job_detail"]["job_id"], job);
    assert!(out.lines().count() > 2, "{out}");

    let (code, v) = e.json(&["resume", &job]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "verified");

    // Unknown jobs are errors.
    let (code, _) = e.json(&["pause", "no-such-job"]);
    assert_eq!(code, 1);
}

#[cfg(unix)]
#[test]
fn an_unreadable_clip_fails_the_offload() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc_geteuid() } == 0 {
        return; // root reads anything
    }
    let e = Env::new();
    let src = e.card("C001", 3, 10_000);
    let bad = src.join("CLIPS/C001.MOV");
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (code, v) = e.json(&["offload", s(&src), "-d", s(&e.dest("a")), "--copies", "1"]);
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["outcome"], "failed");
}

#[cfg(unix)]
extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

#[test]
fn bench_daemon_and_volumes() {
    let e = Env::new();
    let (code, v) = e.json(&["daemon", "status"]);
    assert_eq!(code, 0);
    assert_eq!(v["running"], false);

    let d = e.dest("bench");
    let (code, v) = e.json(&["bench", "-d", s(&d), "--size-mib", "4", "--files", "2"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["bytes"], 4 << 20);
    assert_eq!(v["outcome"], "verified");
    // The bench cleans up after itself.
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);

    let (code, v) = e.json(&["daemon", "status"]);
    assert_eq!(code, 0);
    assert_eq!(v["running"], true);
    assert_eq!(Path::new(v["data_dir"].as_str().unwrap()), e.home.as_path());

    let (code, v) = e.json(&["volumes"]);
    assert_eq!(code, 0);
    assert!(v.is_array());

    let (code, v) = e.json(&["daemon", "stop"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "stopping");
    // It goes away (the lock is released when the process exits).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (_, v) = e.json(&["daemon", "status"]);
        if v["running"] == false {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "daemon still running");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Records `api/fixtures/*.jsonl` (event envelopes, then a `job_detail`
/// line), the input of the Swift decode tests and of `wrangled --replay`.
/// Opt-in: `WRANGLE_RECORD_FIXTURES=1 cargo test -p wrangle --test cli record`.
/// Temp paths become /Volumes/…, and drive serials are replaced.
#[test]
fn record_api_fixtures() {
    if std::env::var_os("WRANGLE_RECORD_FIXTURES").is_none() {
        return;
    }
    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../api/fixtures");
    std::fs::create_dir_all(&out_dir).unwrap();

    // Clean: two destinations, verified.
    let e = Env::new();
    let src = e.card("A001", 3, 50_000);
    let (code, v) = e.json(&[
        "offload",
        s(&src),
        "-d",
        s(&e.dest("SHUTTLE_A")),
        "-d",
        s(&e.dest("SHUTTLE_B")),
        "--token",
        "production=Fixture",
    ]);
    assert_eq!(code, 0, "{v}");
    record(
        &e,
        v["job_id"].as_str().unwrap(),
        &out_dir.join("clean.jsonl"),
    );

    // A clip that cannot be read: failed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let src = e.card("B001", 3, 50_000);
        let bad = src.join("CLIPS/C001.MOV");
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (code, v) = e.json(&["offload", s(&src), "-d", s(&e.dest("SHUTTLE_A"))]);
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(code, 3, "{v}");
        record(
            &e,
            v["job_id"].as_str().unwrap(),
            &out_dir.join("failed_file.jsonl"),
        );
    }

    // Paused at once, then resumed to the end.
    let src = e.card("C001", 40, 200_000);
    let (_, v) = e.json(&[
        "offload",
        s(&src),
        "-d",
        s(&e.dest("SHUTTLE_A")),
        "-d",
        s(&e.dest("SHUTTLE_B")),
        "--detach",
    ]);
    let job = v["job_id"].as_str().unwrap().to_string();
    assert_eq!(e.json(&["pause", &job]).0, 0);
    assert_eq!(e.json(&["watch", &job]).0, 5);
    assert_eq!(e.json(&["resume", &job]).0, 0);
    record(&e, &job, &out_dir.join("paused_resumed.jsonl"));
}

/// Every buffered event of `job`, then its detail, scrubbed.
fn record(e: &Env, job: &str, to: &Path) {
    use std::time::Duration;
    use wrangle_api::client::Client;
    use wrangle_api::endpoint::Endpoint;
    use wrangle_api::{method, JobDetail, JobRef, SubscribeParams, Subscribed, Topic};

    let mut c = Client::connect(&Endpoint::for_data_dir(&e.home), "fixture-recorder").unwrap();
    let _: Subscribed = c
        .call(
            method::SUBSCRIBE,
            &SubscribeParams {
                topics: vec![Topic::Jobs],
                job_id: Some(job.to_string()),
                since_seq: Some(0),
            },
        )
        .unwrap();
    let mut lines = Vec::new();
    while let Some(ev) = c.next_event(Some(Duration::from_millis(500))).unwrap() {
        lines.push(serde_json::to_value(&ev).unwrap());
    }
    let d: JobDetail = c
        .call(
            method::JOB_GET,
            &JobRef {
                job_id: job.to_string(),
            },
        )
        .unwrap();
    lines.push(serde_json::json!({ "job_detail": d }));

    let mut ids = std::collections::BTreeSet::new();
    for l in &lines {
        drive_ids(l, &mut ids);
    }
    let base = e.base.to_string_lossy().into_owned();
    // The default {machine} and {operator} tokens name this computer and
    // its user.
    let mut people = Vec::new();
    if let Some(t) = d.report.as_ref().map(|r| &r.tokens) {
        for (k, fake) in [("machine", "DIT-CART.local"), ("operator", "dit")] {
            if let Some(v) = t.get(k).filter(|v| !v.is_empty()) {
                people.push((format!("\"{v}\""), format!("\"{fake}\"")));
            }
        }
    }
    let mut text = String::new();
    for l in &lines {
        let mut t = serde_json::to_string(l).unwrap();
        t = t.replace(&base, "/Volumes");
        for (real, fake) in &people {
            t = t.replace(real.as_str(), fake);
        }
        for (i, id) in ids.iter().enumerate() {
            let prefix = id.split(':').next().unwrap_or("serial");
            t = t.replace(id.as_str(), &format!("{prefix}:FIXTURE-DRIVE-{}", i + 1));
        }
        text.push_str(&t);
        text.push('\n');
    }
    assert!(!text.contains(&base));
    std::fs::write(to, text).unwrap();
}

/// Strings that identify a real drive.
fn drive_ids(v: &Value, out: &mut std::collections::BTreeSet<String>) {
    match v {
        Value::String(s)
            if ["serial:", "wwid:", "uuid:", "bsd:", "dev:", "drive:"]
                .iter()
                .any(|p| s.starts_with(p)) =>
        {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|x| drive_ids(x, out)),
        Value::Object(o) => o.values().for_each(|x| drive_ids(x, out)),
        _ => {}
    }
}

#[test]
fn single_files_are_offloaded_verified_and_never_safe() {
    let e = Env::new();
    let src = e.card("A001", 4, 10_000);
    let (a, b) = (e.dest("a"), e.dest("b"));
    let clip = |i: usize| src.join(format!("CLIPS/C{i:03}.MOV"));

    // Files: a folder named after the one that holds them.
    let (c0, c1) = (clip(0), clip(1));
    let (code, v) = e.json(&["offload", s(&c0), s(&c1), "-d", s(&a), "-d", s(&b)]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["outcome"], "verified");
    assert_eq!(v["safe_to_format"]["safe"], false);
    assert_eq!(v["files"].as_array().unwrap().len(), 2);
    assert!(b.join("CLIPS/C001.MOV").is_file() && !b.join("CLIPS/C002.MOV").exists());

    // --only keeps the card's structure.
    let (code, v) = e.json(&["offload", s(&src), "--only", "CLIPS/C002.MOV", "-d", s(&a)]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["selection"][0], "CLIPS/C002.MOV");
    assert!(a.join("A001/CLIPS/C002.MOV").is_file());
    assert!(!a.join("A001/CLIPS/C000.MOV").exists());

    let (code, v) = e.json(&["offload", s(&src), "--only", "nope", "-d", s(&a)]);
    assert_eq!((code, &v["kind"]), (4, &Value::from("scan")), "{v}");
    let (code, _) = e.json(&["offload", s(&src), s(&c0), "-d", s(&a)]);
    assert_eq!(code, 1, "a folder and a file");
}
