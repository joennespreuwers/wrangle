//! Mock daemon: serves a recorded event stream so UI work can run without
//! real cards and drives (plan §10).
//!
//! A recording is JSON Lines, as `wrangle watch --raw` writes it: event
//! envelopes (`{"seq":…,"time":…,"event":{…}}`), and `{"job_detail":{…}}`
//! snapshots that answer `job.get` / `job.list`. Every subscriber gets the
//! whole stream from the start, with the recorded timing divided by the
//! speed factor.

use crate::server::{self, params, result, Conn, Handler};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wrangle_api::endpoint::Endpoint;
use wrangle_api::{
    code, method, DaemonStatus, EventEnvelope, Hello, HelloParams, JobDetail, JobInfo, JobRef,
    Notification, RpcError, SubscribeParams, Subscribed, API_VERSION,
};

#[derive(Debug, Clone, Default)]
pub struct Recording {
    pub events: Vec<EventEnvelope>,
    pub jobs: Vec<JobDetail>,
}

impl Recording {
    pub fn parse(text: &str) -> Result<Recording, String> {
        let mut r = Recording::default();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let v: Value =
                serde_json::from_str(line).map_err(|e| format!("line {}: {e}", i + 1))?;
            if let Some(j) = v.get("job_detail") {
                let j: JobDetail = serde_json::from_value(j.clone())
                    .map_err(|e| format!("line {}: job_detail: {e}", i + 1))?;
                r.jobs.retain(|x| x.job_id != j.job_id);
                r.jobs.push(j);
            } else {
                r.events.push(
                    serde_json::from_value(v).map_err(|e| format!("line {}: event: {e}", i + 1))?,
                );
            }
        }
        Ok(r)
    }
}

struct Replay {
    rec: Recording,
    speed: f64,
    ep: Endpoint,
    /// Per connection: set to stop the stream of its current subscription.
    streams: Mutex<HashMap<u64, Arc<AtomicBool>>>,
}

impl Replay {
    fn stop_stream(&self, conn: u64) {
        if let Some(old) = self.streams.lock().expect("streams").remove(&conn) {
            old.store(true, Ordering::SeqCst);
        }
    }
}

fn line(env: &EventEnvelope) -> String {
    let n = Notification {
        jsonrpc: "2.0".into(),
        method: wrangle_api::EVENT_NOTIFICATION.into(),
        params: serde_json::to_value(env).expect("event"),
    };
    serde_json::to_string(&n).expect("notification") + "\n"
}

impl Handler for Replay {
    fn should_stop(&self) -> bool {
        false
    }

    fn disconnected(&self, conn: &Conn) {
        self.stop_stream(conn.id);
    }

    fn handle(&self, conn: &Conn, m: &str, p: Value) -> Result<Value, RpcError> {
        match m {
            method::HELLO => {
                let h: HelloParams = params(p)?;
                server::hello(conn, &h)?;
                result(Hello {
                    api_version: API_VERSION.into(),
                    daemon_version: format!("{} (replay)", crate::VERSION),
                    pid: std::process::id(),
                    data_dir: self.ep.data_dir.clone(),
                })
            }
            method::DAEMON_STATUS => result(DaemonStatus {
                api_version: API_VERSION.into(),
                daemon_version: format!("{} (replay)", crate::VERSION),
                pid: std::process::id(),
                data_dir: self.ep.data_dir.clone(),
                started_unix: 0,
                active_jobs: Vec::new(),
                active_verify_tasks: Vec::new(),
                clients: 1,
                last_seq: self.rec.events.last().map_or(0, |e| e.seq),
            }),
            method::SUBSCRIBE => {
                // Like the real daemon: filters apply, `since_seq` skips what
                // the client has, and a new subscription replaces the old one.
                let s = params::<SubscribeParams>(p)?;
                let since = s.since_seq.unwrap_or(u64::MAX);
                let events: Vec<EventEnvelope> = self
                    .rec
                    .events
                    .iter()
                    .filter(|e| {
                        crate::bus::wants(&s.topics, s.job_id.as_deref(), &e.event)
                            && (since == u64::MAX || e.seq > since)
                    })
                    .cloned()
                    .collect();
                self.stop_stream(conn.id);
                let stop = Arc::new(AtomicBool::new(false));
                self.streams
                    .lock()
                    .expect("streams")
                    .insert(conn.id, Arc::clone(&stop));
                let tx = conn.tx.clone();
                let speed = self.speed.max(0.001);
                std::thread::spawn(move || {
                    let mut prev = events.first().map_or(0.0, |e| e.time);
                    for e in events {
                        let wait = ((e.time - prev) / speed).clamp(0.0, 10.0);
                        prev = e.time;
                        std::thread::sleep(Duration::from_secs_f64(wait));
                        if stop.load(Ordering::SeqCst) || tx.send(line(&e)).is_err() {
                            return;
                        }
                    }
                });
                result(Subscribed {
                    seq: 0,
                    missed: false,
                })
            }
            method::UNSUBSCRIBE => {
                self.stop_stream(conn.id);
                result(wrangle_api::Empty {})
            }
            method::JOB_GET => {
                let id = params::<JobRef>(p)?.job_id;
                let j = self
                    .rec
                    .jobs
                    .iter()
                    .find(|j| j.job_id == id)
                    .cloned()
                    .ok_or_else(|| RpcError::new(code::NOT_FOUND, format!("no such job: {id}")))?;
                result(j)
            }
            method::JOB_LIST => result(
                self.rec
                    .jobs
                    .iter()
                    .map(|j| JobInfo {
                        job_id: j.job_id.clone(),
                        source: j.source.clone(),
                        state: j.state,
                        reason: j.reason.clone(),
                        created_unix: j.created_unix,
                        outcome: j.report.as_ref().map(|r| r.outcome),
                        progress: None,
                    })
                    .collect::<Vec<_>>(),
            ),
            method::CARD_LIST
            | method::VOLUME_LIST
            | method::PRESET_LIST
            | method::CATALOG_SEARCH => result(Vec::<Value>::new()),
            other => Err(RpcError::new(
                code::METHOD_NOT_FOUND,
                format!("{other} is not available in replay mode"),
            )),
        }
    }
}

/// Serves `file` on `ep` until the process is stopped.
pub fn serve(ep: &Endpoint, file: &Path, speed: f64) -> Result<(), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let rec = Recording::parse(&text)?;
    ep.prepare_dir().map_err(|e| e.to_string())?;
    let _lock = crate::platform::InstanceLock::try_acquire(&ep.lock_file())
        .map_err(|e| e.to_string())?
        .ok_or("a daemon already serves this data folder; use another --data-dir")?;
    let listener = server::bind(ep).map_err(|e| e.to_string())?;
    eprintln!(
        "wrangled: replaying {} event(s) from {} on {}",
        rec.events.len(),
        file.display(),
        ep.address.display()
    );
    server::serve(
        listener,
        Arc::new(Replay {
            rec,
            speed,
            ep: ep.clone(),
            streams: Mutex::new(HashMap::new()),
        }),
    );
    Ok(())
}
