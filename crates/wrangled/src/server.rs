//! The local-socket server: one thread per connection, newline-delimited
//! JSON-RPC 2.0. A [`Handler`] answers the calls (the real daemon, or the
//! replaying mock).

use crossbeam_channel::Sender;
use interprocess::local_socket::{prelude::*, Listener, ListenerOptions, Stream};
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use wrangle_api::{code, endpoint::Endpoint, Request, Response, RpcError};

/// One client connection.
pub struct Conn {
    pub id: u64,
    /// Outgoing lines (responses and events), written in order.
    pub tx: Sender<String>,
    /// `api.hello` succeeded.
    pub hello: AtomicBool,
}

pub trait Handler: Send + Sync + 'static {
    fn handle(&self, conn: &Conn, method: &str, params: Value) -> Result<Value, RpcError>;
    fn connected(&self, _conn: &Conn) {}
    fn disconnected(&self, _conn: &Conn) {}
    /// Stop accepting connections and return from [`serve`].
    fn should_stop(&self) -> bool;
}

/// Binds the endpoint. The socket folder is user-only; on Windows the pipe
/// admits only its owner and SYSTEM.
pub fn bind(ep: &Endpoint) -> io::Result<Listener> {
    ep.prepare_dir()?;
    #[cfg(unix)]
    {
        // A stale socket from a daemon that died: the caller holds the
        // instance lock, so nobody else is listening on it.
        let _ = std::fs::remove_file(&ep.address);
    }
    let opts = ListenerOptions::new().name(ep.name()?);
    #[cfg(windows)]
    let opts = {
        use interprocess::os::windows::{
            local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
        };
        // Protected DACL: generic all for the owner and SYSTEM only.
        let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;OW)(A;;GA;;;SY)")
            .expect("no NUL in SDDL");
        opts.security_descriptor(SecurityDescriptor::deserialize(&sddl)?)
    };
    let listener = opts.create_sync()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ep.address, std::fs::Permissions::from_mode(0o600));
    }
    Ok(listener)
}

/// Accepts connections until the handler says stop. [`wake`] unblocks the
/// accept after a stop was requested.
pub fn serve(listener: Listener, handler: Arc<dyn Handler>) {
    let ids = AtomicU64::new(1);
    for stream in listener.incoming() {
        if handler.should_stop() {
            break;
        }
        let Ok(stream) = stream else { continue };
        let id = ids.fetch_add(1, Ordering::Relaxed);
        let h = Arc::clone(&handler);
        let _ = std::thread::Builder::new()
            .name(format!("wrangled-conn-{id}"))
            .spawn(move || connection(id, stream, h));
    }
}

/// Connects to our own socket so a blocked accept returns.
pub fn wake(ep: &Endpoint) {
    if let Ok(name) = ep.name() {
        let _ = Stream::connect(name);
    }
}

/// Lines queued for one client at most: room for every buffered event plus
/// some replies. A client that stops reading loses its event subscription
/// when this is full; replies then wait for it, so its connection thread
/// stops reading requests too. Memory per client stays bounded.
pub const QUEUE: usize = crate::bus::RING + 1_000;

/// The longest request line accepted. Requests are small JSON objects; a
/// longer line ends the connection.
pub const MAX_LINE: u64 = 4 << 20;

fn connection(id: u64, stream: Stream, h: Arc<dyn Handler>) {
    let stream = Arc::new(stream);
    let (tx, rx) = crossbeam_channel::bounded::<String>(QUEUE);
    let writer = {
        let s = Arc::clone(&stream);
        std::thread::spawn(move || {
            for line in rx {
                if (&*s).write_all(line.as_bytes()).is_err() || (&*s).flush().is_err() {
                    return;
                }
            }
        })
    };
    let conn = Conn {
        id,
        tx,
        hello: AtomicBool::new(false),
    };
    h.connected(&conn);
    let mut r = BufReader::new(&*stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match io::Read::take(&mut r, MAX_LINE).read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if !bytes.ends_with(b"\n") && bytes.len() as u64 >= MAX_LINE {
            let reply = Response {
                jsonrpc: "2.0".into(),
                id: Value::Null,
                result: None,
                error: Some(RpcError::new(
                    code::INVALID_REQUEST,
                    format!("request longer than {MAX_LINE} bytes"),
                )),
            };
            let mut text = serde_json::to_string(&reply).expect("response serialises");
            text.push('\n');
            let _ = conn.tx.send(text);
            break;
        }
        let reply = match std::str::from_utf8(&bytes) {
            Ok(line) if line.trim().is_empty() => continue,
            Ok(line) => dispatch(&conn, &*h, line),
            // Not UTF-8: say so, and keep the connection.
            Err(e) => Some(Response {
                jsonrpc: "2.0".into(),
                id: Value::Null,
                result: None,
                error: Some(RpcError::new(
                    code::PARSE_ERROR,
                    format!("the request is not UTF-8 ({e})"),
                )),
            }),
        };
        if let Some(reply) = reply {
            let mut text = serde_json::to_string(&reply).expect("response serialises");
            text.push('\n');
            if conn.tx.send(text).is_err() {
                break;
            }
        }
    }
    h.disconnected(&conn);
    drop(conn);
    let _ = writer.join();
}

fn dispatch(conn: &Conn, h: &dyn Handler, line: &str) -> Option<Response> {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return Some(Response {
                jsonrpc: "2.0".into(),
                id: Value::Null,
                result: None,
                error: Some(RpcError::new(
                    if serde_json::from_str::<Value>(line).is_ok() {
                        code::INVALID_REQUEST
                    } else {
                        code::PARSE_ERROR
                    },
                    e.to_string(),
                )),
            })
        }
    };
    let id = req.id.clone();
    let res = if req.jsonrpc != "2.0" {
        Err(RpcError::new(
            code::INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
        ))
    } else if req.method != wrangle_api::method::HELLO && !conn.hello.load(Ordering::SeqCst) {
        Err(RpcError::new(
            code::VERSION_MISMATCH,
            "call api.hello first",
        ))
    } else {
        // A panic in a handler must not take the daemon down.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            h.handle(conn, &req.method, req.params)
        }))
        .unwrap_or_else(|_| {
            Err(RpcError::new(
                code::INTERNAL_ERROR,
                "internal error (panic)",
            ))
        })
    };
    let id = id?; // a notification gets no reply
    Some(match res {
        Ok(v) => Response {
            jsonrpc: "2.0".into(),
            id,
            result: Some(v),
            error: None,
        },
        Err(e) => Response {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(e),
        },
    })
}

/// Parses params, or `INVALID_PARAMS`. `null` reads as `{}`.
pub fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    let v = if v.is_null() {
        Value::Object(Default::default())
    } else {
        v
    };
    serde_json::from_value(v).map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))
}

pub fn result<T: serde::Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
}

/// Checks `api.hello` and marks the connection.
pub fn hello(conn: &Conn, p: &wrangle_api::HelloParams) -> Result<(), RpcError> {
    let theirs = wrangle_api::major(&p.api_version);
    if theirs.is_none() || theirs != wrangle_api::major(wrangle_api::API_VERSION) {
        return Err(RpcError::new(
            code::VERSION_MISMATCH,
            format!(
                "{} speaks API {}, this daemon speaks {}: update the older one",
                p.client,
                p.api_version,
                wrangle_api::API_VERSION
            ),
        ));
    }
    conn.hello.store(true, Ordering::SeqCst);
    Ok(())
}
