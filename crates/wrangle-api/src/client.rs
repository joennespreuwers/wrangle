//! A blocking client: connect (starting the daemon if needed), call
//! methods, read events.

use crate::endpoint::Endpoint;
use crate::{
    method, DaemonStatus, Empty, EventEnvelope, Hello, HelloParams, Request, Response, RpcError,
    ShutdownParams, API_VERSION, EVENT_NOTIFICATION,
};
use crossbeam_channel::{Receiver, RecvTimeoutError};
use interprocess::local_socket::{prelude::*, Stream};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum ClientError {
    /// No daemon is listening (and none was started).
    NotRunning(io::Error),
    Io(io::Error),
    /// The daemon answered with an error.
    Rpc(RpcError),
    /// The daemon sent something that isn't valid API JSON.
    Protocol(String),
    /// The daemon closed the connection (it exited or crashed).
    Closed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(e) => write!(f, "the Wrangle daemon is not running ({e})"),
            ClientError::Io(e) => write!(f, "daemon connection: {e}"),
            ClientError::Rpc(e) => write!(f, "{}", e.message),
            ClientError::Protocol(e) => write!(f, "daemon protocol error: {e}"),
            ClientError::Closed => write!(f, "the Wrangle daemon closed the connection"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

enum Incoming {
    Response(Box<Response>),
    Event(Box<EventEnvelope>),
    Bad(String),
    /// An event type from a newer daemon: ignored.
    Skip,
    Closed,
}

pub struct Client {
    stream: Arc<Stream>,
    /// The thread that reads the daemon's lines; ended on drop.
    reader: Option<std::thread::JoinHandle<()>>,
    rx: Receiver<Incoming>,
    events: VecDeque<EventEnvelope>,
    next_id: u64,
    /// The daemon's answer to `api.hello`.
    pub hello: Hello,
}

impl Drop for Client {
    /// Closes the connection. The reader thread holds the stream too and
    /// would wait for the daemon forever, keeping the connection (and, on
    /// Windows, the daemon's pipe instance) open: its read is ended first.
    fn drop(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        #[cfg(unix)]
        {
            use std::os::fd::{AsFd, AsRawFd};
            let Stream::UdSocket(s) = &*self.stream;
            // SAFETY: a valid socket, still owned by `self.stream`.
            unsafe { libc::shutdown(s.as_fd().as_raw_fd(), libc::SHUT_RDWR) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsHandle, AsRawHandle};
            use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo};
            let Stream::NamedPipe(s) = &*self.stream;
            let until = Instant::now() + Duration::from_secs(1);
            // A read that starts just after a cancel would block again, so
            // cancel until the thread is gone.
            while !reader.is_finished() && Instant::now() < until {
                // SAFETY: valid handles, owned by `self.stream` and `reader`.
                unsafe {
                    CancelIoEx(s.as_handle().as_raw_handle() as _, std::ptr::null());
                    CancelSynchronousIo(reader.as_raw_handle() as _);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if reader.is_finished() {
            let _ = reader.join();
        }
    }
}

impl Client {
    /// Connects to a running daemon and does the handshake.
    pub fn connect(ep: &Endpoint, client_name: &str) -> Result<Client, ClientError> {
        let stream = Stream::connect(ep.name()?).map_err(ClientError::NotRunning)?;
        let stream = Arc::new(stream);
        let (tx, rx) = crossbeam_channel::unbounded();
        let reader = Arc::clone(&stream);
        let reader = std::thread::Builder::new()
            .name("wrangle-client-reader".into())
            .spawn(move || {
                let mut r = BufReader::new(&*reader);
                let mut line = String::new();
                loop {
                    line.clear();
                    match r.read_line(&mut line) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(Incoming::Closed);
                            return;
                        }
                        Ok(_) => {}
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    if tx.send(parse_incoming(&line)).is_err() {
                        return;
                    }
                }
            })
            .map_err(ClientError::Io)?;
        let mut c = Client {
            stream,
            reader: Some(reader),
            rx,
            events: VecDeque::new(),
            next_id: 1,
            hello: Hello {
                api_version: String::new(),
                daemon_version: String::new(),
                pid: 0,
                data_dir: Default::default(),
            },
        };
        c.hello = c.call(
            method::HELLO,
            &HelloParams {
                client: client_name.to_string(),
                api_version: API_VERSION.to_string(),
            },
        )?;
        Ok(c)
    }

    /// Calls a method and waits for its result. Events that arrive
    /// meanwhile are kept for [`Client::next_event`].
    pub fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request {
            jsonrpc: "2.0".into(),
            id: Some(Value::from(id)),
            method: method.into(),
            params: serde_json::to_value(params)
                .map_err(|e| ClientError::Protocol(e.to_string()))?,
        };
        let mut line = serde_json::to_string(&req).expect("request serialises");
        line.push('\n');
        (&*self.stream).write_all(line.as_bytes())?;
        (&*self.stream).flush()?;
        loop {
            match self.rx.recv() {
                Ok(Incoming::Response(r)) if r.id == id => {
                    if let Some(e) = r.error {
                        return Err(ClientError::Rpc(e));
                    }
                    let v = r.result.unwrap_or(Value::Null);
                    return serde_json::from_value(v)
                        .map_err(|e| ClientError::Protocol(format!("{method} result: {e}")));
                }
                Ok(Incoming::Response(_)) | Ok(Incoming::Skip) => {}
                Ok(Incoming::Event(e)) => self.events.push_back(*e),
                Ok(Incoming::Bad(e)) => return Err(ClientError::Protocol(e)),
                Ok(Incoming::Closed) | Err(_) => return Err(ClientError::Closed),
            }
        }
    }

    /// The next event, waiting up to `timeout` (`None`: forever).
    /// `Ok(None)`: timed out.
    pub fn next_event(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<EventEnvelope>, ClientError> {
        if let Some(e) = self.events.pop_front() {
            return Ok(Some(e));
        }
        loop {
            let got = match timeout {
                Some(t) => match self.rx.recv_timeout(t) {
                    Ok(x) => x,
                    Err(RecvTimeoutError::Timeout) => return Ok(None),
                    Err(RecvTimeoutError::Disconnected) => return Err(ClientError::Closed),
                },
                None => self.rx.recv().map_err(|_| ClientError::Closed)?,
            };
            match got {
                Incoming::Event(e) => return Ok(Some(*e)),
                Incoming::Response(_) | Incoming::Skip => {}
                Incoming::Bad(e) => return Err(ClientError::Protocol(e)),
                Incoming::Closed => return Err(ClientError::Closed),
            }
        }
    }
}

fn parse_incoming(line: &str) -> Incoming {
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Incoming::Bad(format!("not JSON: {e}")),
    };
    if v.get("method").and_then(Value::as_str) == Some(EVENT_NOTIFICATION) {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        return match serde_json::from_value::<EventEnvelope>(params) {
            Ok(e) => Incoming::Event(Box::new(e)),
            Err(_) => Incoming::Skip,
        };
    }
    match serde_json::from_value::<Response>(v) {
        Ok(r) => Incoming::Response(Box::new(r)),
        Err(e) => Incoming::Bad(format!("unexpected message: {e}")),
    }
}

/// How to start the daemon when none is running.
pub struct Spawn<'a> {
    /// The `wrangled` executable.
    pub exe: &'a Path,
    /// Restart an idle daemon whose version differs from this one (after a
    /// `brew upgrade`, say). A busy daemon is kept.
    pub want_version: Option<&'a str>,
    /// How long to wait for a started daemon to listen.
    pub timeout: Duration,
}

/// Connects to the daemon for `ep`, starting it first when it isn't
/// running.
pub fn connect_or_spawn(
    ep: &Endpoint,
    client_name: &str,
    spawn: &Spawn,
) -> Result<Client, ClientError> {
    match Client::connect(ep, client_name) {
        Ok(mut c) => {
            // A replay daemon (`wrangled --replay`) is never restarted: it is
            // a recording, started on purpose.
            let stale = spawn.want_version.is_some_and(|v| {
                v != c.hello.daemon_version && !c.hello.daemon_version.ends_with(" (replay)")
            });
            if !stale {
                return Ok(c);
            }
            let status: DaemonStatus = c.call(method::DAEMON_STATUS, &Empty {})?;
            if !status.active_jobs.is_empty() || !status.active_verify_tasks.is_empty() {
                return Ok(c);
            }
            let _: Result<Empty, _> =
                c.call(method::DAEMON_SHUTDOWN, &ShutdownParams { force: false });
            drop(c);
            wait_gone(ep, Duration::from_secs(10));
        }
        Err(ClientError::NotRunning(_)) => {
            // Refused while the socket exists: the daemon may only be busy
            // accepting (many clients at once). Try again briefly before
            // starting another one.
            let deadline = Instant::now() + Duration::from_secs(1);
            while ep.address.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                if let Ok(c) = Client::connect(ep, client_name) {
                    return Ok(c);
                }
            }
        }
        // It closed the connection during the handshake: it was exiting
        // (idle) just as we connected. Start a new one.
        Err(ClientError::Closed) => wait_gone(ep, Duration::from_secs(2)),
        Err(e) => return Err(e),
    }
    start_daemon(ep, spawn.exe)?;
    let deadline = Instant::now() + spawn.timeout;
    loop {
        match Client::connect(ep, client_name) {
            Ok(c) => return Ok(c),
            Err(ClientError::NotRunning(e)) if Instant::now() >= deadline => {
                return Err(ClientError::NotRunning(io::Error::new(
                    e.kind(),
                    format!(
                        "started {} but it did not answer: {e}.{} See {}",
                        spawn.exe.display(),
                        last_log_line(ep)
                            .map(|l| format!(" It logged: {l}."))
                            .unwrap_or_default(),
                        ep.log_file().display()
                    ),
                )))
            }
            Err(ClientError::NotRunning(_)) | Err(ClientError::Closed) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e),
        }
    }
}

/// The last line the daemon logged: why it did not start, usually.
fn last_log_line(ep: &Endpoint) -> Option<String> {
    let text = std::fs::read(ep.log_file()).ok()?;
    let tail = &text[text.len().saturating_sub(4096)..];
    String::from_utf8_lossy(tail)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
}

fn wait_gone(ep: &Endpoint, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if Stream::connect(match ep.name() {
            Ok(n) => n,
            Err(_) => return,
        })
        .is_err()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts `wrangled` detached from this terminal and process group, with its
/// output appended to the log file. A second daemon started by a racing
/// client exits at once (it can't take the lock).
pub fn start_daemon(ep: &Endpoint, exe: &Path) -> Result<(), ClientError> {
    use std::process::{Command, Stdio};
    std::fs::create_dir_all(&ep.data_dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ep.log_file())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--data-dir")
        .arg(&ep.data_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A session of its own: closing the terminal or pressing Ctrl-C in
        // it never reaches the daemon. Then fork once more and let the
        // middle process exit, so the daemon is reparented to init/launchd
        // at once: some terminals (IDE panels) kill a closed tab's whole
        // process tree, sessions included, by following parent links.
        // The spawn still reports an exec failure: the grandchild holds the
        // error pipe until it execs.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                match libc::fork() {
                    -1 => Err(io::Error::last_os_error()),
                    0 => Ok(()),
                    _ => libc::_exit(0),
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    // Windows starts children with every inheritable handle of this process,
    // including our own stdout/stderr. A daemon holding those would keep a
    // pipe reading this command's output (`wrangle … | tee`, a test harness)
    // open until the daemon exits.
    #[cfg(windows)]
    let _guard = NoInheritStdio::new();
    let mut child = cmd.spawn().map_err(|e| {
        ClientError::NotRunning(io::Error::new(
            e.kind(),
            format!("cannot start {}: {e}", exe.display()),
        ))
    })?;
    // On Unix this is the middle process, which has already exited: reap it.
    #[cfg(unix)]
    let _ = child.wait();
    #[cfg(not(unix))]
    let _ = &mut child;
    Ok(())
}

/// Clears the inherit flag of this process's standard handles, and restores
/// it when dropped.
#[cfg(windows)]
struct NoInheritStdio(Vec<(windows_sys::Win32::Foundation::HANDLE, u32)>);

#[cfg(windows)]
impl NoInheritStdio {
    fn new() -> NoInheritStdio {
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut saved = Vec::new();
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls on this process's own std handles.
            unsafe {
                let h = GetStdHandle(which);
                if h.is_null() || h == INVALID_HANDLE_VALUE {
                    continue;
                }
                let mut flags = 0u32;
                if GetHandleInformation(h, &mut flags) == 0 || flags & HANDLE_FLAG_INHERIT == 0 {
                    continue;
                }
                if SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) != 0 {
                    saved.push((h, flags & HANDLE_FLAG_INHERIT));
                }
            }
        }
        NoInheritStdio(saved)
    }
}

#[cfg(windows)]
impl Drop for NoInheritStdio {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        for &(h, f) in &self.0 {
            // SAFETY: as above.
            unsafe {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, f);
            }
        }
    }
}
