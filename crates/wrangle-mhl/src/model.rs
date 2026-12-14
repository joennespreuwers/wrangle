//! Plain data records for one ASC MHL generation (a "hash list").

use crate::error::{Error, Result};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, Utc};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// A date with its UTC offset, as written in MHL files.
pub type Timestamp = DateTime<FixedOffset>;

/// Hash format names defined by ASC MHL v1.0, in the order the schema
/// requires them inside one `<hash>` element.
pub const HASH_FORMATS: [&str; 6] = ["c4", "md5", "sha1", "xxh128", "xxh3", "xxh64"];

/// `ascmhl`'s default ignore patterns. Every generation should carry them.
pub const DEFAULT_IGNORE_PATTERNS: [&str; 3] = [".DS_Store", "ascmhl", "ascmhl/"];

/// Is `format` one of the ASC MHL hash format names?
pub fn is_known_format(format: &str) -> bool {
    HASH_FORMATS.contains(&format)
}

/// The current time with the local UTC offset.
pub fn now() -> Timestamp {
    Local::now().fixed_offset()
}

/// Converts a file time (e.g. an mtime) to a local-offset timestamp.
pub fn timestamp_from_system_time(t: SystemTime) -> Timestamp {
    DateTime::<Local>::from(t).fixed_offset()
}

pub(crate) fn format_timestamp(ts: &Timestamp, with_micros: bool) -> String {
    // Matches Python's `datetime.isoformat()`: microseconds only when non-zero.
    if with_micros && ts.timestamp_subsec_micros() != 0 {
        ts.format("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    } else {
        ts.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
    }
}

pub(crate) fn parse_timestamp(s: &str) -> Result<Timestamp> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t);
    }
    // xs:dateTime allows a missing offset; read it as UTC.
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(n.and_utc().fixed_offset());
        }
    }
    Err(Error::Parse(format!("invalid date {s:?}")))
}

pub(crate) fn filename_timestamp(ts: &Timestamp) -> String {
    ts.with_timezone(&Utc)
        .format("%Y-%m-%d_%H%M%SZ")
        .to_string()
}

pub(crate) fn filename_timestamp_legacy(ts: &Timestamp) -> String {
    ts.with_timezone(&Utc).format("%Y-%m-%d_%H%M%S").to_string()
}

/// Checks an already `/`-separated relative path.
pub(crate) fn mhl_path_check(path: &str) -> Result<()> {
    let bad = path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|c| c.is_empty() || c == "..");
    if bad {
        Err(Error::InvalidPath(path.to_string()))
    } else {
        Ok(())
    }
}

/// Turns a relative path into the `/`-separated form used inside MHL files.
///
/// On Windows both `\` and `/` separate components. Absolute paths, `..`
/// and non-UTF-8 names are rejected.
pub fn mhl_path(path: &Path) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(
                p.to_str()
                    .ok_or_else(|| Error::InvalidPath(path.display().to_string()))?,
            ),
            Component::CurDir => {}
            _ => return Err(Error::InvalidPath(path.display().to_string())),
        }
    }
    if parts.is_empty() {
        return Err(Error::InvalidPath(path.display().to_string()));
    }
    Ok(parts.join("/"))
}

/// Turns an MHL (`/`-separated) relative path into a native path under
/// `root`. `None` when it would leave `root`: a `..` part, or a part that
/// is a path of its own on this system (`C:`, `\\server`). A history can
/// come from anywhere; nothing in it may point outside its folder.
pub fn local_path(root: &Path, mhl_path: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    for part in mhl_path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        let mut c = Path::new(part).components();
        match (c.next(), c.next()) {
            (Some(Component::Normal(n)), None) if n == part => p.push(part),
            _ => return None,
        }
    }
    Some(p)
}

/// Result of a hash comparison, recorded per hash value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HashAction {
    /// First time this file was hashed in this history.
    Original,
    /// Matches the value recorded earlier.
    Verified,
    /// Does not match the value recorded earlier.
    Failed,
}

impl HashAction {
    pub fn as_str(self) -> &'static str {
        match self {
            HashAction::Original => "original",
            HashAction::Verified => "verified",
            HashAction::Failed => "failed",
        }
    }

    pub(crate) fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "original" => Ok(HashAction::Original),
            "verified" => Ok(HashAction::Verified),
            // ascmhl uses "new" internally and rewrites it to "verified".
            "new" => Ok(HashAction::Verified),
            "failed" => Ok(HashAction::Failed),
            other => Err(Error::Parse(format!("unknown hash action {other:?}"))),
        }
    }
}

/// `<process>` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessType {
    /// Files hashed where they are (e.g. sealing a card or folder).
    InPlace,
    /// Files hashed as part of a copy.
    Transfer,
    /// A flattened manifest (written by `ascmhl flatten`).
    Flatten,
}

impl ProcessType {
    pub fn as_str(self) -> &'static str {
        match self {
            ProcessType::InPlace => "in-place",
            ProcessType::Transfer => "transfer",
            ProcessType::Flatten => "flatten",
        }
    }

    pub(crate) fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "in-place" => Ok(ProcessType::InPlace),
            "transfer" => Ok(ProcessType::Transfer),
            "flatten" => Ok(ProcessType::Flatten),
            other => Err(Error::Parse(format!("unknown process type {other:?}"))),
        }
    }
}

/// One hash value of a file, or one content/structure pair of a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashValue {
    /// Format name, e.g. `xxh64` or `md5` (see [`HASH_FORMATS`]).
    pub format: String,
    /// The value as written in the file (hex, or a C4 ID).
    pub value: String,
    /// Directory structure hash (directories and root hashes only).
    pub structure: Option<String>,
    pub action: Option<HashAction>,
    pub hash_date: Option<Timestamp>,
}

impl HashValue {
    pub fn new(format: impl Into<String>, value: impl Into<String>) -> Self {
        HashValue {
            format: format.into(),
            value: value.into(),
            structure: None,
            action: None,
            hash_date: None,
        }
    }

    pub fn with_action(mut self, action: HashAction) -> Self {
        self.action = Some(action);
        self
    }

    pub fn with_hash_date(mut self, date: Timestamp) -> Self {
        self.hash_date = Some(date);
        self
    }
}

/// One `<hash>` (file) or `<directoryhash>` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaHash {
    /// Relative to the history root, always `/`-separated.
    pub path: String,
    pub is_directory: bool,
    pub size: Option<u64>,
    pub creation_date: Option<Timestamp>,
    pub last_modification_date: Option<Timestamp>,
    pub hashes: Vec<HashValue>,
    /// Set when the file was renamed since an earlier generation.
    pub previous_path: Option<String>,
}

impl MediaHash {
    /// A file record. `path` is relative to the history root; native
    /// separators are converted to `/`.
    pub fn file(
        path: impl AsRef<Path>,
        size: u64,
        mtime: Option<SystemTime>,
        hashes: Vec<HashValue>,
    ) -> Result<Self> {
        Ok(MediaHash {
            path: mhl_path(path.as_ref())?,
            is_directory: false,
            size: Some(size),
            creation_date: None,
            last_modification_date: mtime.map(timestamp_from_system_time),
            hashes,
            previous_path: None,
        })
    }

    /// A directory record. Each hash should carry a `structure` value.
    pub fn directory(
        path: impl AsRef<Path>,
        mtime: Option<SystemTime>,
        hashes: Vec<HashValue>,
    ) -> Result<Self> {
        Ok(MediaHash {
            path: mhl_path(path.as_ref())?,
            is_directory: true,
            size: None,
            creation_date: None,
            last_modification_date: mtime.map(timestamp_from_system_time),
            hashes,
            previous_path: None,
        })
    }

    /// The hash value recorded in `format`, if any.
    pub fn hash(&self, format: &str) -> Option<&HashValue> {
        self.hashes.iter().find(|h| h.format == format)
    }
}

/// `<tool version="…">name</tool>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    pub version: Option<String>,
}

/// `<author>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Author {
    pub name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub role: Option<String>,
}

/// `<creatorinfo>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorInfo {
    pub creation_date: Timestamp,
    pub hostname: String,
    pub tool: Tool,
    pub authors: Vec<Author>,
    pub location: Option<String>,
    pub comment: Option<String>,
}

impl CreatorInfo {
    /// Creator info for Wrangle: tool `Wrangle <version>`, this host, now.
    pub fn wrangle(version: &str) -> Self {
        CreatorInfo {
            creation_date: now(),
            hostname: gethostname::gethostname().to_string_lossy().into_owned(),
            tool: Tool {
                name: "Wrangle".to_string(),
                version: Some(version.to_string()),
            },
            authors: Vec::new(),
            location: None,
            comment: None,
        }
    }

    /// Sets the free-text `<comment>`, e.g. the verification mode used.
    pub fn with_comment(mut self, comment: impl Into<String>) -> Self {
        self.comment = Some(comment.into());
        self
    }
}

/// One `<hashlistreference>`: a generation of a nested (child) history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashListReference {
    /// Path of the child's `.mhl` file, relative to this history's root,
    /// `/`-separated (e.g. `A001/ascmhl/0001_A001_….mhl`).
    pub path: String,
    /// C4 ID of that file.
    pub c4: String,
}

/// One generation: the contents of one `.mhl` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashList {
    pub creator_info: CreatorInfo,
    pub process: ProcessType,
    /// Optional `<roothash>`: content + structure hash of the history root.
    pub root_hash: Vec<HashValue>,
    pub ignore_patterns: Vec<String>,
    pub hashes: Vec<MediaHash>,
    pub references: Vec<HashListReference>,
}

impl HashList {
    /// An empty hash list with the default ignore patterns.
    pub fn new(creator_info: CreatorInfo, process: ProcessType) -> Self {
        HashList {
            creator_info,
            process,
            root_hash: Vec::new(),
            ignore_patterns: DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            hashes: Vec::new(),
            references: Vec::new(),
        }
    }

    /// Adds patterns that are not already present, keeping order.
    pub fn add_ignore_patterns<I, S>(&mut self, patterns: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for p in patterns {
            let p = p.into();
            if !self.ignore_patterns.contains(&p) {
                self.ignore_patterns.push(p);
            }
        }
    }

    /// The file or directory entry for `path` (`/`-separated).
    pub fn find(&self, path: &str) -> Option<&MediaHash> {
        self.hashes.iter().find(|m| m.path == path)
    }
}

/// One `<hashlist>` entry of `ascmhl_chain.xml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainEntry {
    pub sequence_nr: Option<u32>,
    /// File name of the generation, relative to the `ascmhl` folder.
    pub path: String,
    /// Reference hash format; always `c4` in practice.
    pub format: String,
    pub value: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_isoformat() {
        let t = parse_timestamp("2026-12-03T13:40:34.928864+01:00").unwrap();
        assert_eq!(
            format_timestamp(&t, true),
            "2026-12-03T13:40:34.928864+01:00"
        );
        assert_eq!(format_timestamp(&t, false), "2026-12-03T13:40:34+01:00");
        let t = parse_timestamp("2026-12-03T13:40:34+00:00").unwrap();
        assert_eq!(format_timestamp(&t, true), "2026-12-03T13:40:34+00:00");
        assert_eq!(filename_timestamp(&t), "2026-12-03_134034Z");
        let t = parse_timestamp("2026-12-03T13:40:34").unwrap();
        assert_eq!(format_timestamp(&t, false), "2026-12-03T13:40:34+00:00");
    }

    #[test]
    fn mhl_paths() {
        assert_eq!(
            mhl_path(&Path::new("a").join("b").join("c.mov")).unwrap(),
            "a/b/c.mov"
        );
        assert_eq!(mhl_path(Path::new("./a/b")).unwrap(), "a/b");
        assert!(mhl_path(Path::new("../a")).is_err());
        assert!(mhl_path(Path::new("")).is_err());
        #[cfg(windows)]
        assert_eq!(
            mhl_path(Path::new(r"Clips\A001\C001.mov")).unwrap(),
            "Clips/A001/C001.mov"
        );
        #[cfg(unix)]
        assert_eq!(mhl_path(Path::new("/abs")).ok(), None);
    }

    #[test]
    fn local_paths() {
        let p = local_path(Path::new("root"), "a/b/c.mov").unwrap();
        for bad in ["../x", "a/../../x", ".."] {
            assert_eq!(local_path(Path::new("root"), bad), None, "{bad}");
        }
        assert_eq!(p, Path::new("root").join("a").join("b").join("c.mov"));
    }
}
