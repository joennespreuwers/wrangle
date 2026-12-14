//! The Wrangle daemon API (plan §2.2): the one contract between the copy
//! engine (`wrangled`) and every client (the `wrangle` CLI, the macOS app).
//!
//! - **Transport:** JSON-RPC 2.0, one JSON object per line, over a local
//!   socket ([`endpoint`]): a Unix socket in a user-only folder, or a named
//!   pipe for the current user only on Windows.
//! - **Handshake:** the first call is `api.hello`; the daemon refuses a
//!   client whose `api_version` has another major version.
//! - **Events:** after `subscribe`, the daemon sends `event` notifications
//!   ([`EventEnvelope`]) with a gap-free sequence number. A client that
//!   reconnects passes `since_seq` to catch up.
//! - **State lives in the daemon.** Clients hold nothing that `job.get` /
//!   `job.list` / `card.list` can't give back.
//!
//! The JSON Schema in `api/wrangle-api.schema.json` is generated from these
//! types ([`schema`]); CI fails when the two drift, and when a change is not
//! additive against the frozen `api/frozen/1.0.0.schema.json`.

pub mod client;
pub mod endpoint;
mod schema;
pub mod types;

pub use schema::schema;
pub use types::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The API version this crate implements. Frozen at 1.0.0; afterwards only
/// additive changes (minor) or fixes (patch).
pub const API_VERSION: &str = "1.2.0";

/// The major version of an `x.y.z` string.
pub fn major(version: &str) -> Option<u64> {
    version.split('.').next()?.parse().ok()
}

/// Name of the event notification.
pub const EVENT_NOTIFICATION: &str = "event";

/// JSON-RPC error codes. The standard ones, plus Wrangle's own.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// No such job, card, preset or verify task.
    pub const NOT_FOUND: i64 = -32001;
    /// The request can't be built (bad preset, unmounted drive, bad
    /// token): the CLI's usage errors.
    pub const BAD_REQUEST: i64 = -32002;
    /// `api.hello` with another major version, or a call before it.
    pub const VERSION_MISMATCH: i64 = -32003;
    /// The source is already in an active job, or the daemon is busy.
    pub const BUSY: i64 = -32004;
    /// The job can't be resumed (cancelled, card changed, …).
    pub const CANNOT_RESUME: i64 = -32005;
}

/// One request line (client → daemon).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    /// Absent for a notification (the daemon sends no reply). `null` is an
    /// id like any other: it gets a reply.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// A field that is present is `Some`, even when it is `null`.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// One reply line (daemon → client).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// A notification line (daemon → client): the `event` stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// Declares every method once: its name constant, and its params and result
/// types for the schema.
macro_rules! methods {
    ($( $(#[doc = $doc:literal])* $konst:ident = $name:literal ($p:ty) -> $r:ty; )*) => {
        /// Method names.
        pub mod method {
            $( $(#[doc = $doc])* pub const $konst: &str = $name; )*
        }

        pub(crate) fn method_table(
            g: &mut schemars::SchemaGenerator,
        ) -> Vec<(&'static str, String, schemars::Schema, schemars::Schema)> {
            vec![$(
                (
                    $name,
                    {
                        let d: Vec<&str> = vec![$($doc.trim()),*];
                        d.join(" ")
                    },
                    g.subschema_for::<$p>(),
                    g.subschema_for::<$r>(),
                ),
            )*]
        }
    };
}

methods! {
    /// Handshake; the first call on every connection.
    HELLO = "api.hello" (HelloParams) -> Hello;
    /// Daemon version, uptime, active jobs, clients.
    DAEMON_STATUS = "daemon.status" (Empty) -> DaemonStatus;
    /// Stop the daemon. Refused (`BUSY`) while jobs run, unless `force`:
    /// then running jobs are paused first.
    DAEMON_SHUTDOWN = "daemon.shutdown" (ShutdownParams) -> Empty;
    /// Start receiving `event` notifications on this connection.
    SUBSCRIBE = "subscribe" (SubscribeParams) -> Subscribed;
    /// Stop receiving events.
    UNSUBSCRIBE = "unsubscribe" (Empty) -> Empty;
    /// Scan and preflight an offload without writing anything.
    JOB_PLAN = "job.plan" (OffloadRequest) -> Plan;
    /// Start an offload. Returns at once; progress and a preflight refusal
    /// arrive as events.
    JOB_START = "job.start" (OffloadRequest) -> Started;
    /// Pause a running job at the next safe point; it stays resumable.
    JOB_PAUSE = "job.pause" (JobRef) -> Empty;
    /// Continue a paused, interrupted or partial job.
    JOB_RESUME = "job.resume" (ResumeParams) -> Started;
    /// Stop a job for good (a paused one too).
    JOB_CANCEL = "job.cancel" (JobRef) -> Empty;
    /// Recent jobs, most recent first.
    JOB_LIST = "job.list" (ListParams) -> Vec<JobInfo>;
    /// Everything about one job, including its latest report.
    JOB_GET = "job.get" (JobRef) -> JobDetail;
    /// Cards offloaded recently with their SAFE TO FORMAT verdict.
    CARD_LIST = "card.list" (CardListParams) -> Vec<CardSummary>;
    /// One card by fingerprint.
    CARD_STATUS = "card.status" (CardRef) -> CardSummary;
    /// Mounted volumes with labels and UUIDs.
    VOLUME_LIST = "volume.list" (Empty) -> Vec<Volume>;
    /// Presets saved in the daemon's data folder.
    PRESET_LIST = "preset.list" (Empty) -> Vec<PresetInfo>;
    PRESET_GET = "preset.get" (PresetName) -> Preset;
    /// Create or replace a preset.
    PRESET_SAVE = "preset.save" (PresetSave) -> Empty;
    PRESET_DELETE = "preset.delete" (PresetName) -> Empty;
    /// Re-check a folder against its ASC MHL history, uncached.
    VERIFY_START = "verify.start" (VerifyParams) -> VerifyStarted;
    VERIFY_GET = "verify.get" (VerifyRef) -> VerifyTask;
    /// Stop a running verification; it ends in state `cancelled`, without a
    /// verdict. Since 1.1.
    VERIFY_CANCEL = "verify.cancel" (VerifyRef) -> Empty;
    /// Find a clip in every job ever run.
    CATALOG_SEARCH = "catalog.search" (SearchParams) -> Vec<CatalogueHit>;
}
