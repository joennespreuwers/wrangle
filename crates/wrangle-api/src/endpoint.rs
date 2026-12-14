//! Where the daemon listens. Both sides compute it the same way from the
//! data folder, so a client finds the daemon that owns that folder's
//! journal:
//!
//! - **Unix:** `<data folder>/run/wrangled.sock`. The `run` folder is
//!   user-only (0700), so no other user can connect. On Linux, the default
//!   data folder uses `$XDG_RUNTIME_DIR/wrangle/wrangled.sock` instead when
//!   that is set.
//! - **Windows:** the named pipe `\\.\pipe\wrangled-<user>-<id>`, where
//!   `<id>` is the FNV-1a 64 hash (hex) of the data folder path as UTF-8.
//!   The pipe only admits its owner and SYSTEM.
//!
//! The data folder is `$WRANGLE_HOME`, else the platform's per-user data
//! folder (`~/Library/Application Support/Wrangle`, `$XDG_DATA_HOME/wrangle`,
//! `%APPDATA%\Wrangle`).

use interprocess::local_socket::Name;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Journal, presets, reports library and the daemon's log.
    pub data_dir: PathBuf,
    /// Socket path (Unix) or pipe path (Windows).
    pub address: PathBuf,
}

impl Endpoint {
    /// From `$WRANGLE_HOME` or the platform default.
    pub fn from_env() -> Endpoint {
        let data_dir = wrangle_core::journal::data_dir();
        let custom = std::env::var_os("WRANGLE_HOME").is_some_and(|v| !v.is_empty());
        Self::build(data_dir, custom)
    }

    /// For an explicit data folder (tests, `wrangled --data-dir`).
    pub fn for_data_dir(data_dir: impl Into<PathBuf>) -> Endpoint {
        Self::build(data_dir.into(), true)
    }

    #[cfg(unix)]
    fn build(data_dir: PathBuf, custom: bool) -> Endpoint {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty() && cfg!(target_os = "linux") && !custom)
            .map(|r| PathBuf::from(r).join("wrangle"));
        let dir = runtime.unwrap_or_else(|| data_dir.join("run"));
        Endpoint {
            address: dir.join("wrangled.sock"),
            data_dir,
        }
    }

    #[cfg(windows)]
    fn build(data_dir: PathBuf, _custom: bool) -> Endpoint {
        let user: String = std::env::var("USERNAME")
            .unwrap_or_else(|_| "user".into())
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let id = fnv1a(data_dir.to_string_lossy().as_bytes());
        Endpoint {
            address: PathBuf::from(format!(r"\\.\pipe\wrangled-{user}-{id:016x}")),
            data_dir,
        }
    }

    /// The journal database.
    pub fn journal(&self) -> PathBuf {
        self.data_dir.join("wrangle.db")
    }

    /// Held (exclusive file lock) by the running daemon.
    pub fn lock_file(&self) -> PathBuf {
        self.data_dir.join("wrangled.lock")
    }

    /// The daemon's own log (stderr of an auto-started daemon).
    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("wrangled.log")
    }

    pub fn presets_dir(&self) -> PathBuf {
        self.data_dir.join("presets")
    }

    pub fn reports_dir(&self) -> PathBuf {
        self.data_dir.join("reports")
    }

    /// The local-socket name for `interprocess`.
    pub fn name(&self) -> io::Result<Name<'static>> {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        self.address.clone().to_fs_name::<GenericFilePath>()
    }

    /// Creates the socket's folder, user-only (Unix).
    pub fn prepare_dir(&self) -> io::Result<()> {
        // A data folder we create is user-only: the journal lists every
        // card and path. One the user made (WRANGLE_HOME) keeps its mode.
        #[cfg(unix)]
        if !self.data_dir.exists() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&self.data_dir)?;
            std::fs::set_permissions(&self.data_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        std::fs::create_dir_all(&self.data_dir)?;
        #[cfg(unix)]
        if let Some(dir) = self.address.parent() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

/// FNV-1a 64: stable across builds and languages (the Swift app uses it to
/// find the pipe too).
pub fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Path of `p` made absolute against the current directory (clients send
/// absolute paths: the daemon has its own working directory).
pub fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    std::env::current_dir()
        .map(|d| d.join(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_vectors() {
        assert_eq!(fnv1a(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a(b"a"), 0xaf63dc4c8601ec8c);
    }

    #[test]
    fn data_dir_endpoint_is_inside_it_on_unix() {
        let e = Endpoint::for_data_dir("/x/y");
        if cfg!(unix) {
            assert_eq!(e.address, PathBuf::from("/x/y/run/wrangled.sock"));
        } else {
            assert!(e
                .address
                .to_string_lossy()
                .starts_with(r"\\.\pipe\wrangled-"));
        }
        assert_eq!(e.journal(), PathBuf::from("/x/y/wrangle.db"));
    }
}
