//! Connecting to the daemon (starting it when needed).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use wrangle_api::client::{connect_or_spawn, Client, Spawn};
use wrangle_api::endpoint::Endpoint;

pub const CLIENT: &str = concat!("wrangle-cli ", env!("CARGO_PKG_VERSION"));

/// The `wrangled` next to this executable (`$WRANGLED` overrides it).
pub fn daemon_exe() -> PathBuf {
    if let Some(p) = std::env::var_os("WRANGLED").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let name = if cfg!(windows) {
        "wrangled.exe"
    } else {
        "wrangled"
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Connects, starting the daemon when none runs, and restarting an idle
/// one of another version.
pub fn connect() -> Result<Client, ExitCode> {
    let ep = Endpoint::from_env();
    let exe = daemon_exe();
    connect_or_spawn(
        &ep,
        CLIENT,
        &Spawn {
            exe: &exe,
            want_version: Some(env!("CARGO_PKG_VERSION")),
            timeout: Duration::from_secs(15),
        },
    )
    .map_err(|e| {
        eprintln!("cannot reach the Wrangle daemon: {e}");
        ExitCode::from(1)
    })
}

/// Prints an error (as JSON with `--json`) and returns exit code 1.
pub fn fail(msg: &str, json: bool) -> ExitCode {
    if json {
        println!(
            "{}",
            serde_json::json!({ "outcome": "error", "error": msg })
        );
    } else {
        eprintln!("{msg}");
    }
    ExitCode::from(1)
}
