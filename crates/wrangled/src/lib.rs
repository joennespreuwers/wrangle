//! `wrangled`: the Wrangle daemon (plan §2). It owns the journal, runs every
//! offload on its own thread, and serves the JSON-RPC API
//! ([`wrangle_api`]) to the CLI and the app. Offloads keep running when a
//! client exits or crashes; clients rebuild their view from the daemon.

mod bus;
mod daemon;
mod platform;
pub mod replay;
pub mod request;
mod server;

pub use daemon::{Config, VERSION};

use daemon::{Daemon, DaemonHandler};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use wrangle_api::endpoint::Endpoint;
use wrangle_api::Event;

/// A started daemon.
pub struct Running {
    daemon: Arc<Daemon>,
    server: Option<std::thread::JoinHandle<()>>,
    _lock: platform::InstanceLock,
}

/// Why [`start`] did not start a daemon.
#[derive(Debug)]
pub enum StartError {
    /// Another daemon already serves this data folder.
    AlreadyRunning,
    Io(io::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::AlreadyRunning => {
                write!(f, "another wrangled already serves this data folder")
            }
            StartError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for StartError {
    fn from(e: io::Error) -> Self {
        StartError::Io(e)
    }
}

/// Takes the instance lock, opens the journal (jobs left running by a dead
/// daemon become paused), binds the socket and starts serving.
pub fn start(cfg: Config) -> Result<Running, StartError> {
    let ep = cfg.endpoint.clone();
    ep.prepare_dir()?;
    let lock =
        platform::InstanceLock::try_acquire(&ep.lock_file())?.ok_or(StartError::AlreadyRunning)?;
    let daemon = Arc::new(Daemon::new(cfg.clone())?);
    let listener = server::bind(&ep)?;

    if let Some(every) = cfg.volume_poll {
        let d = Arc::clone(&daemon);
        std::thread::Builder::new()
            .name("wrangled-volumes".into())
            .spawn(move || watch_volumes(&d, every))?;
    }
    if let Some(idle) = cfg.idle_exit {
        let d = Arc::clone(&daemon);
        std::thread::Builder::new()
            .name("wrangled-idle".into())
            .spawn(move || {
                while !d.stopping() {
                    std::thread::sleep(Duration::from_millis(200));
                    if d.idle_for().is_some_and(|t| t >= idle) {
                        eprintln!("wrangled: idle, exiting");
                        d.request_stop(false);
                    }
                }
            })?;
    }
    let handler: Arc<dyn server::Handler> = Arc::new(DaemonHandler(Arc::clone(&daemon)));
    let server = std::thread::Builder::new()
        .name("wrangled-accept".into())
        .spawn(move || server::serve(listener, handler))?;
    Ok(Running {
        daemon,
        server: Some(server),
        _lock: lock,
    })
}

impl Running {
    pub fn endpoint(&self) -> &Endpoint {
        &self.daemon.cfg.endpoint
    }

    /// Asks the daemon to stop. With `force`, running jobs are paused first
    /// (they stay resumable); without it, it stops once they end.
    pub fn stop(&self, force: bool) {
        self.daemon.request_stop(force);
    }

    /// Waits until the daemon stopped, then cleans up its socket.
    pub fn wait(mut self) {
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        self.daemon.join_workers();
        self.daemon.let_clients_go(Duration::from_secs(2));
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.daemon.cfg.endpoint.address);
        }
    }

    /// A handle that can stop the daemon from another thread (signals).
    pub fn stopper(&self) -> impl Fn(bool) + Send + Sync + 'static {
        let d = Arc::clone(&self.daemon);
        move |force| d.request_stop(force)
    }
}

fn watch_volumes(d: &Daemon, every: Duration) {
    let key = |v: &wrangle_io::Volume| (v.mount.clone(), v.uuid.clone(), v.label.clone());
    let mut known = wrangle_io::volumes().unwrap_or_default();
    while !d.stopping() {
        std::thread::sleep(every);
        let Ok(now) = wrangle_io::volumes() else {
            continue;
        };
        for v in &now {
            if !known.iter().any(|k| key(k) == key(v)) {
                d.bus.publish(Event::VolumeMounted { volume: v.clone() });
            }
        }
        for v in &known {
            if !now.iter().any(|k| key(k) == key(v)) {
                d.bus.publish(Event::VolumeUnmounted { volume: v.clone() });
            }
        }
        known = now;
    }
}

const USAGE: &str = "\
wrangled: the Wrangle daemon. Normally started by `wrangle` (or the app).

usage: wrangled [--data-dir DIR] [--idle-exit SECS] [--replay FILE [--speed N]]

  --data-dir DIR    journal, presets, reports and the socket (default:
                    $WRANGLE_HOME, else the per-user data folder)
  --idle-exit SECS  exit after SECS with no jobs and no clients (default
                    600; 0 = never)
  --replay FILE     mock daemon: serve a recorded event stream (from
                    `wrangle watch --raw`) instead of running offloads
  --speed N         replay N times faster (default 1)
";

/// The `wrangled` binary.
pub fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    let mut args = std::env::args().skip(1);
    let mut data_dir = None;
    let mut idle = Some(Duration::from_secs(600));
    let mut replay_file = None;
    let mut speed = 1.0f64;
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        let r: Result<(), String> = (|| {
            match a.as_str() {
                "--data-dir" => data_dir = Some(std::path::PathBuf::from(val("--data-dir")?)),
                "--idle-exit" => {
                    let s: u64 = val("--idle-exit")?
                        .parse()
                        .map_err(|_| "--idle-exit takes seconds".to_string())?;
                    idle = (s > 0).then(|| Duration::from_secs(s));
                }
                "--replay" => replay_file = Some(std::path::PathBuf::from(val("--replay")?)),
                "--speed" => {
                    speed = val("--speed")?
                        .parse()
                        .map_err(|_| "--speed takes a number".to_string())?
                }
                "--version" | "-V" => {
                    println!("wrangled {VERSION} (API {})", wrangle_api::API_VERSION);
                    std::process::exit(0);
                }
                "--help" | "-h" => {
                    print!("{USAGE}");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
            }
            Ok(())
        })();
        if let Err(e) = r {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    }
    let ep = match data_dir {
        Some(d) => Endpoint::for_data_dir(d),
        None => Endpoint::from_env(),
    };
    if let Some(file) = replay_file {
        return match replay::serve(&ep, &file, speed) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("wrangled --replay: {e}");
                ExitCode::from(1)
            }
        };
    }
    let mut cfg = Config::new(ep);
    cfg.idle_exit = idle;
    let running = match start(cfg) {
        Ok(r) => r,
        Err(StartError::AlreadyRunning) => {
            // A racing auto-start: the other daemon serves.
            eprintln!("wrangled: already running");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("wrangled: cannot start: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "wrangled {VERSION} (pid {}) serving {}",
        std::process::id(),
        running.endpoint().address.display()
    );
    let stop = running.stopper();
    // SIGTERM / SIGINT / SIGHUP (or Ctrl-C on Windows): pause running jobs
    // cleanly so they stay resumable, then exit.
    let _ = ctrlc::set_handler(move || stop(true));
    running.wait();
    eprintln!("wrangled: stopped");
    ExitCode::SUCCESS
}
