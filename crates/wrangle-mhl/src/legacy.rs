//! Legacy MHL 1.1 ("Media Hash List", mediahashlist.org) export and import.
//!
//! This is the pre-ASC format most post houses still ask for: one
//! `<folder>_<YYYY-MM-DD>_<HHMMSS>.mhl` file per sealed folder, placed in
//! that folder, listing every file with its size, dates and hashes. The
//! layout follows Pomfort's reference `mhl-tool` (`<hashlist version="1.1">`,
//! two-space indent, blank lines between blocks, UTC dates with `Z`) and the
//! `MediaHashList_v1_1.xsd` schema.
//!
//! Hash formats map from ASC MHL names: `md5` → `<md5>`, `sha1` → `<sha1>`,
//! `xxh64` → `<xxhash64be>` (canonical big-endian hex). MHL 1.1 has no
//! xxh3, xxh128 or C4; those values are left out. An entry with no
//! representable format is rejected.

use crate::error::{io_err, Error, Result};
use crate::history::{sync_dir, write_atomic};
use crate::model::{filename_timestamp_legacy, mhl_path_check, now, MediaHash, Timestamp};
use crate::parse::{perr, Ev, Pump};
use crate::write::{escape, Writer};
use chrono::{DateTime, NaiveDateTime, Utc};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

/// `<creatorinfo>` of an MHL 1.1 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCreatorInfo {
    /// Full name of the operator (optional).
    pub name: Option<String>,
    pub username: String,
    pub hostname: String,
    /// E.g. `Wrangle ver. 0.1.0` (the reference tool writes `mhl ver. 0.2.0`).
    pub tool: String,
    /// Source description (optional), e.g. the card or volume name.
    pub source: Option<String>,
    pub start_date: Option<Timestamp>,
    pub finish_date: Option<Timestamp>,
    /// Free text, written as CDATA. Use it for the verification mode.
    pub log: Option<String>,
}

impl LegacyCreatorInfo {
    /// Creator info for Wrangle on this host and user.
    pub fn wrangle(version: &str, start: Timestamp, finish: Timestamp) -> Self {
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".to_string());
        LegacyCreatorInfo {
            name: None,
            username,
            hostname: gethostname::gethostname().to_string_lossy().into_owned(),
            tool: format!("Wrangle ver. {version}"),
            source: None,
            start_date: Some(start),
            finish_date: Some(finish),
            log: None,
        }
    }
}

/// A parsed MHL 1.x file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyHashList {
    /// The `version` attribute, e.g. `1.1` or `1.0`.
    pub version: String,
    pub creator_info: LegacyCreatorInfo,
    /// Entries with hash formats mapped to ASC MHL names (`xxhash64be` and
    /// the deprecated little-endian `xxhash64` both become `xxh64`; 32-bit
    /// `xxhash` becomes `xxh32` in hex). Each hash's `hash_date` holds the
    /// entry's `<hashdate>`.
    pub hashes: Vec<MediaHash>,
}

/// The MHL 1.1 element name for an ASC MHL format name, if it has one.
pub fn legacy_tag(format: &str) -> Option<&'static str> {
    match format {
        "md5" => Some("md5"),
        "sha1" => Some("sha1"),
        "xxh64" => Some("xxhash64be"),
        _ => None,
    }
}

/// `<folder>_<YYYY-MM-DD>_<HHMMSS>.mhl` (start time in UTC), as `mhl-tool`
/// names files.
pub fn file_name(folder_name: &str, start: &Timestamp) -> String {
    format!("{folder_name}_{}.mhl", filename_timestamp_legacy(start))
}

/// Ignore pattern matching the MHL 1.1 files [`file_name`] produces for
/// `folder_name`. Add it to the ASC MHL generation's ignore patterns when
/// a legacy file is written into the same folder, so neither Wrangle nor
/// `ascmhl` reports it as a new file.
pub fn ignore_pattern(folder_name: &str) -> String {
    format!("{folder_name}_????-??-??_??????.mhl")
}

fn date(ts: &Timestamp) -> String {
    ts.with_timezone(&Utc)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Streaming MHL 1.1 writer.
pub struct LegacyWriter<W: io::Write> {
    w: Writer<W>,
    fallback_date: Timestamp,
}

impl<W: io::Write> LegacyWriter<W> {
    /// Writes the XML declaration and `<creatorinfo>`.
    pub fn begin(sink: W, creator: &LegacyCreatorInfo) -> Result<Self> {
        let start = creator
            .start_date
            .ok_or_else(|| perr("legacy creator info needs a start date"))?;
        let finish = creator.finish_date.unwrap_or(start);
        let mut w = Writer::new(sink);
        w.raw("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<hashlist version=\"1.1\">\n\n");
        w.open(1, "creatorinfo", &[])?;
        if let Some(n) = &creator.name {
            w.leaf(2, "name", &[], n)?;
        }
        w.leaf(2, "username", &[], &creator.username)?;
        w.leaf(2, "hostname", &[], &creator.hostname)?;
        w.leaf(2, "tool", &[], &creator.tool)?;
        if let Some(s) = &creator.source {
            w.leaf(2, "source", &[], s)?;
        }
        w.leaf(2, "startdate", &[], &date(&start))?;
        w.leaf(2, "finishdate", &[], &date(&finish))?;
        if let Some(log) = &creator.log {
            // Check for characters XML cannot hold; CDATA needs no escaping.
            escape(&mut String::new(), log, false)?;
            w.indent(2);
            w.raw("<log><![CDATA[");
            w.raw(&log.replace("]]>", "]]]]><![CDATA[>"));
            w.raw("]]>\n");
            w.indent(2);
            w.raw("</log>\n");
        }
        w.close(1, "creatorinfo");
        w.raw("\n");
        w.emit()?;
        Ok(LegacyWriter {
            w,
            fallback_date: finish,
        })
    }

    /// Writes one `<hash>` entry. Directory entries are skipped (MHL 1.1
    /// lists files only). The `<hashdate>` is the first hash's date, or the
    /// finish date.
    pub fn write_entry(&mut self, m: &MediaHash) -> Result<()> {
        if m.is_directory {
            return Ok(());
        }
        mhl_path_check(&m.path)?;
        let values: Vec<(&str, &str)> = m
            .hashes
            .iter()
            .filter_map(|h| legacy_tag(&h.format).map(|t| (t, h.value.as_str())))
            .collect();
        if values.is_empty() {
            let formats: Vec<&str> = m.hashes.iter().map(|h| h.format.as_str()).collect();
            return Err(Error::UnsupportedHashFormat(format!(
                "{} for MHL 1.1 ({})",
                formats.join(", "),
                m.path
            )));
        }
        let hash_date = m
            .hashes
            .iter()
            .find_map(|h| h.hash_date)
            .unwrap_or(self.fallback_date);
        let w = &mut self.w;
        let r = (|| {
            w.open(1, "hash", &[])?;
            w.leaf(2, "file", &[], &m.path)?;
            w.leaf(2, "size", &[], &m.size.unwrap_or(0).to_string())?;
            if let Some(c) = &m.creation_date {
                w.leaf(2, "creationdate", &[], &date(c))?;
            }
            let modified = m.last_modification_date.unwrap_or(hash_date);
            w.leaf(2, "lastmodificationdate", &[], &date(&modified))?;
            for (tag, value) in &values {
                w.leaf(2, tag, &[], value)?;
            }
            w.leaf(2, "hashdate", &[], &date(&hash_date))?;
            w.close(1, "hash");
            w.raw("\n");
            Ok(())
        })();
        if r.is_err() {
            w.out.clear();
            return r;
        }
        w.emit()
    }

    /// Closes the document and returns the sink.
    pub fn finish(mut self) -> Result<W> {
        self.w.raw("</hashlist>\n");
        self.w.emit()?;
        self.w.sink.flush().map_err(Error::Write)?;
        Ok(self.w.sink)
    }
}

/// Serializes an MHL 1.1 file to bytes.
pub fn write_legacy<'a, I>(creator: &LegacyCreatorInfo, entries: I) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = &'a MediaHash>,
{
    let mut w = LegacyWriter::begin(Vec::new(), creator)?;
    for m in entries {
        w.write_entry(m)?;
    }
    w.finish()
}

/// Writes `<dir>/<folder>_<date>_<time>.mhl` for the folder `dir` (paths in
/// `entries` are relative to `dir`). Written to a temporary name, synced,
/// then renamed. Returns the file's path.
pub fn write_legacy_file<'a, I>(
    dir: &Path,
    creator: &LegacyCreatorInfo,
    entries: I,
) -> Result<PathBuf>
where
    I: IntoIterator<Item = &'a MediaHash>,
{
    let start = creator.start_date.unwrap_or_else(now);
    let dir_abs = std::path::absolute(dir).map_err(io_err(dir))?;
    let folder = dir_abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let path = dir_abs.join(file_name(&folder, &start));
    if path.exists() {
        return Err(Error::Io {
            path,
            source: io::Error::from(io::ErrorKind::AlreadyExists),
        });
    }
    let bytes = write_legacy(creator, entries)?;
    write_atomic(&path, &bytes)?;
    sync_dir(&dir_abs);
    Ok(path)
}

/// Lenient date parsing: RFC 3339, and the `YYYY-MM-DD HH-MM-SS` /
/// `YYYY-MM-DD HH:MM:SS` forms of MHL 1.0 (read as UTC).
fn parse_legacy_date(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t);
    }
    for fmt in [
        "%Y-%m-%d %H-%M-%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(n.and_utc().fixed_offset());
        }
    }
    None
}

/// Converts an MHL 1.1 hash element to an ASC format name and value.
fn from_legacy(tag: &str, value: &str) -> Option<(String, String)> {
    let v = value.trim();
    match tag {
        "md5" | "sha1" => Some((tag.to_string(), v.to_ascii_lowercase())),
        "xxhash64be" => Some(("xxh64".into(), v.to_ascii_lowercase())),
        // Deprecated little-endian hex: reverse the bytes.
        "xxhash64" => {
            if v.len() != 16 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(("xxh64-le".into(), v.to_string()));
            }
            let bytes: Vec<&str> = (0..8).map(|i| &v[i * 2..i * 2 + 2]).collect();
            let be: String = bytes.iter().rev().copied().collect();
            Some(("xxh64".into(), be.to_ascii_lowercase()))
        }
        // 32-bit xxHash as a decimal integer.
        "xxhash" => match v.parse::<u32>() {
            Ok(n) => Some(("xxh32".into(), format!("{n:08x}"))),
            Err(_) => Some(("xxh32-dec".into(), v.to_string())),
        },
        _ => None,
    }
}

/// Parses an MHL 1.x file (UTF-8). Unknown elements are ignored.
pub fn parse_legacy<R: BufRead>(input: R) -> Result<LegacyHashList> {
    let mut p = Pump::new(input);
    let mut stack: Vec<String> = Vec::new();
    let mut version = None;
    let mut creator = LegacyCreatorInfo {
        name: None,
        username: String::new(),
        hostname: String::new(),
        tool: String::new(),
        source: None,
        start_date: None,
        finish_date: None,
        log: None,
    };
    let mut hashes = Vec::new();
    let mut cur: Option<MediaHash> = None;
    let mut cur_date: Option<Timestamp> = None;
    let mut seen_root = false;

    while let Some(ev) = p.next()? {
        match ev {
            Ev::Start(name, a) => {
                if stack.is_empty() {
                    if name != "hashlist" || seen_root {
                        return Err(Error::Parse(format!("unexpected root element <{name}>")));
                    }
                    seen_root = true;
                    version = crate::parse::attr(&a, "version").map(str::to_string);
                }
                if stack.len() == 1 && name == "hash" {
                    cur = Some(MediaHash {
                        path: String::new(),
                        is_directory: false,
                        size: None,
                        creation_date: None,
                        last_modification_date: None,
                        hashes: Vec::new(),
                        previous_path: None,
                    });
                    cur_date = None;
                }
                stack.push(name);
            }
            Ev::End(name, text) => {
                stack.pop();
                let ctx: Vec<&str> = stack.iter().map(String::as_str).collect();
                match (ctx.as_slice(), name.as_str()) {
                    (["hashlist", "creatorinfo"], field) => match field {
                        "name" => creator.name = Some(text),
                        "username" => creator.username = text,
                        "hostname" => creator.hostname = text,
                        "tool" => creator.tool = text,
                        "source" => creator.source = Some(text),
                        "startdate" => creator.start_date = parse_legacy_date(&text),
                        "finishdate" => creator.finish_date = parse_legacy_date(&text),
                        "log" => creator.log = Some(text.trim_end_matches([' ', '\n']).into()),
                        _ => {}
                    },
                    (["hashlist", "hash"], field) => {
                        let m = cur.as_mut().ok_or_else(|| perr("stray hash field"))?;
                        match field {
                            "file" => m.path = text,
                            "size" => {
                                m.size = Some(
                                    text.trim()
                                        .parse()
                                        .map_err(|e| perr(format!("bad size: {e}")))?,
                                )
                            }
                            "creationdate" => m.creation_date = parse_legacy_date(&text),
                            "lastmodificationdate" => {
                                m.last_modification_date = parse_legacy_date(&text)
                            }
                            "hashdate" => cur_date = parse_legacy_date(&text),
                            tag => {
                                if let Some((format, value)) = from_legacy(tag, &text) {
                                    m.hashes.push(crate::model::HashValue::new(format, value));
                                }
                            }
                        }
                    }
                    (["hashlist"], "hash") => {
                        let mut m = cur.take().ok_or_else(|| perr("stray </hash>"))?;
                        if m.path.is_empty() {
                            return Err(perr("hash entry without <file>"));
                        }
                        for h in &mut m.hashes {
                            h.hash_date = cur_date;
                        }
                        hashes.push(m);
                    }
                    _ => {}
                }
            }
        }
    }
    if !seen_root {
        return Err(perr("no <hashlist> element"));
    }
    Ok(LegacyHashList {
        version: version.unwrap_or_default(),
        creator_info: creator,
        hashes,
    })
}
