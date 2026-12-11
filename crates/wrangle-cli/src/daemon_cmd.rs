//! `wrangle daemon`: status, stop, and (optionally) start at login.
//!
//! None of this is needed for normal use: the CLI starts the daemon on first
//! use and the daemon exits when idle. `install` keeps it running from
//! login instead (useful when a GUI or scripts expect it to be there).

use crate::conn;
use clap::Subcommand;
use std::path::PathBuf;
use std::process::ExitCode;
use wrangle_api::client::{Client, ClientError};
use wrangle_api::endpoint::Endpoint;
use wrangle_api::{method, DaemonStatus, Empty, ShutdownParams};

#[derive(Subcommand)]
pub enum DaemonCmd {
    /// Is the daemon running? Version, data folder, active jobs.
    Status,
    /// Stop the daemon. Refused while jobs or verifications run, unless
    /// --force: jobs are then paused (and stay resumable), and
    /// verifications stopped.
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// Start the daemon at login (launchd on macOS, a systemd user unit on
    /// Linux), with no idle exit.
    Install,
    /// Undo `install`.
    Uninstall,
}

pub fn run(cmd: DaemonCmd, json: bool) -> ExitCode {
    match cmd {
        DaemonCmd::Status => status(json),
        DaemonCmd::Stop { force } => stop(force, json),
        DaemonCmd::Install => install(json),
        DaemonCmd::Uninstall => uninstall(json),
    }
}

/// Connects without starting a daemon.
fn existing() -> Result<Option<Client>, String> {
    match Client::connect(&Endpoint::from_env(), conn::CLIENT) {
        Ok(c) => Ok(Some(c)),
        Err(ClientError::NotRunning(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn status(json: bool) -> ExitCode {
    let mut c = match existing() {
        Ok(Some(c)) => c,
        Ok(None) => {
            if json {
                println!("{}", serde_json::json!({ "running": false }));
            } else {
                println!("the Wrangle daemon is not running (it starts on first use)");
            }
            return ExitCode::SUCCESS;
        }
        Err(e) => return conn::fail(&e, json),
    };
    let s: DaemonStatus = match c.call(method::DAEMON_STATUS, &Empty {}) {
        Ok(s) => s,
        Err(e) => return conn::fail(&e.to_string(), json),
    };
    if json {
        let mut v = serde_json::to_value(&s).expect("json");
        v["running"] = true.into();
        println!("{}", serde_json::to_string_pretty(&v).expect("json"));
        return ExitCode::SUCCESS;
    }
    println!(
        "wrangled {} (API {}), pid {}",
        s.daemon_version, s.api_version, s.pid
    );
    println!("data:     {}", s.data_dir.display());
    println!("since:    {}", wrangle_report::local_time(s.started_unix));
    println!("clients:  {}", s.clients);
    if s.active_jobs.is_empty() && s.active_verify_tasks.is_empty() {
        println!("idle");
    }
    for j in &s.active_jobs {
        println!("running job {j}");
    }
    for t in &s.active_verify_tasks {
        println!("running verify {t}");
    }
    ExitCode::SUCCESS
}

fn stop(force: bool, json: bool) -> ExitCode {
    let mut c = match existing() {
        Ok(Some(c)) => c,
        Ok(None) => {
            if json {
                println!("{}", serde_json::json!({ "outcome": "not_running" }));
            } else {
                println!("the Wrangle daemon is not running");
            }
            return ExitCode::SUCCESS;
        }
        Err(e) => return conn::fail(&e, json),
    };
    match c.call::<_, Empty>(method::DAEMON_SHUTDOWN, &ShutdownParams { force }) {
        Ok(_) => {
            if json {
                println!("{}", serde_json::json!({ "outcome": "stopping" }));
            } else {
                println!("stopping the Wrangle daemon");
            }
            ExitCode::SUCCESS
        }
        Err(ClientError::Rpc(e)) if e.code == wrangle_api::code::BUSY => conn::fail(
            &format!("{} (--force on the command line)", e.message),
            json,
        ),
        Err(e) => conn::fail(&e.to_string(), json),
    }
}

const LABEL: &str = "org.wrangle.wrangled";

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Where the login item goes, if this OS has one.
fn unit_path() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        home().map(|h| {
            h.join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"))
        })
    } else if cfg!(target_os = "linux") {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".config")))?;
        Some(base.join("systemd/user/wrangled.service"))
    } else {
        None
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn unit_text(exe: &std::path::Path, data_dir: &std::path::Path) -> String {
    let exe = exe.to_string_lossy();
    let dir = data_dir.to_string_lossy();
    if cfg!(target_os = "macos") {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>--data-dir</string><string>{}</string>
    <string>--idle-exit</string><string>0</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
            xml_escape(&exe),
            xml_escape(&dir)
        )
    } else {
        // systemd quoting: double quotes, with \ and " escaped.
        let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        format!(
            "[Unit]\nDescription=Wrangle offload daemon\n\n[Service]\nExecStart={} --data-dir {} --idle-exit 0\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
            q(&exe),
            q(&dir)
        )
    }
}

fn install(json: bool) -> ExitCode {
    let Some(path) = unit_path() else {
        let msg = "there is no login item on this OS: the CLI starts the daemon when needed";
        if json {
            println!(
                "{}",
                serde_json::json!({ "outcome": "unsupported", "error": msg })
            );
        } else {
            println!("{msg}");
        }
        return ExitCode::SUCCESS;
    };
    let exe = wrangle_api::endpoint::absolute(&conn::daemon_exe());
    if !exe.exists() {
        return conn::fail(
            &format!("cannot find wrangled at {} (set $WRANGLED)", exe.display()),
            json,
        );
    }
    let ep = Endpoint::from_env();
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return conn::fail(&format!("{}: {e}", dir.display()), json);
        }
    }
    if let Err(e) = std::fs::write(&path, unit_text(&exe, &ep.data_dir)) {
        return conn::fail(&format!("{}: {e}", path.display()), json);
    }
    // A daemon started on demand would keep the lock; let the login item
    // take over when it is idle.
    if let Ok(Some(mut c)) = existing() {
        let _ = c.call::<_, Empty>(method::DAEMON_SHUTDOWN, &ShutdownParams { force: false });
    }
    let activated = if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["load", "-w", &path.to_string_lossy()])
    } else {
        run_quiet("systemctl", &["--user", "daemon-reload"])
            && run_quiet(
                "systemctl",
                &["--user", "enable", "--now", "wrangled.service"],
            )
    };
    if json {
        println!(
            "{}",
            serde_json::json!({ "outcome": "installed", "path": path, "activated": activated })
        );
    } else {
        println!("installed {}", path.display());
        if !activated {
            println!("(could not activate it now; it starts at next login)");
        }
    }
    ExitCode::SUCCESS
}

fn uninstall(json: bool) -> ExitCode {
    let Some(path) = unit_path() else {
        if json {
            println!("{}", serde_json::json!({ "outcome": "not_installed" }));
        } else {
            println!("nothing to uninstall on this OS");
        }
        return ExitCode::SUCCESS;
    };
    if !path.exists() {
        if json {
            println!("{}", serde_json::json!({ "outcome": "not_installed" }));
        } else {
            println!("not installed ({} does not exist)", path.display());
        }
        return ExitCode::SUCCESS;
    }
    if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["unload", "-w", &path.to_string_lossy()]);
    } else {
        run_quiet(
            "systemctl",
            &["--user", "disable", "--now", "wrangled.service"],
        );
    }
    if let Err(e) = std::fs::remove_file(&path) {
        return conn::fail(&format!("{}: {e}", path.display()), json);
    }
    if !cfg!(target_os = "macos") {
        run_quiet("systemctl", &["--user", "daemon-reload"]);
    }
    if json {
        println!(
            "{}",
            serde_json::json!({ "outcome": "uninstalled", "path": path })
        );
    } else {
        println!("removed {}", path.display());
    }
    ExitCode::SUCCESS
}

fn run_quiet(cmd: &str, args: &[&str]) -> bool {
    std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_text_quotes_paths() {
        let t = unit_text(
            std::path::Path::new("/opt/a & b/wrangled"),
            std::path::Path::new("/Users/x/\"Wrangle\""),
        );
        if cfg!(target_os = "macos") {
            assert!(t.contains("/opt/a &amp; b/wrangled"));
            assert!(t.contains("&quot;Wrangle&quot;"));
        } else {
            assert!(t.contains("ExecStart=\"/opt/a & b/wrangled\""));
            assert!(t.contains("\\\"Wrangle\\\""));
        }
    }
}
