//! Serialization with the exact layout `ascmhl` (lxml, pretty-printed,
//! two-space indent) produces.

use crate::error::{Error, Result};
use crate::model::{
    format_timestamp, is_known_format, ChainEntry, HashList, HashListReference, HashValue,
    MediaHash, HASH_FORMATS,
};
use std::io;

/// Serializes one generation to the bytes of an `.mhl` file.
pub fn write_hashlist(list: &HashList) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_hashlist_to(&mut out, list)?;
    Ok(out)
}

/// Streams one generation as `.mhl` XML into `sink`.
pub fn write_hashlist_to<W: io::Write>(sink: W, list: &HashList) -> Result<W> {
    let mut w = HashListWriter::begin(sink, list)?;
    for m in &list.hashes {
        w.write_entry(m)?;
    }
    w.finish(&list.references)
}

/// Streaming `.mhl` writer: the header is written by [`begin`], then each
/// entry as it is added, so memory use does not grow with the file count.
///
/// [`begin`]: HashListWriter::begin
pub struct HashListWriter<W: io::Write> {
    w: Writer<W>,
    hashes_open: bool,
}

impl<W: io::Write> HashListWriter<W> {
    /// Writes everything up to `<hashes>`: creator and process info.
    /// `header.hashes` and `header.references` are not written here.
    pub fn begin(sink: W, header: &HashList) -> Result<Self> {
        let mut w = Writer::new(sink);
        w.raw("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        w.raw("<hashlist version=\"2.0\" xmlns=\"urn:ASC:MHL:v2.0\">\n");

        let ci = &header.creator_info;
        w.open(1, "creatorinfo", &[])?;
        w.leaf(
            2,
            "creationdate",
            &[],
            &format_timestamp(&ci.creation_date, false),
        )?;
        w.leaf(2, "hostname", &[], &ci.hostname)?;
        let version = ci.tool.version.as_deref();
        w.leaf(2, "tool", &[("version", version)], &ci.tool.name)?;
        for a in &ci.authors {
            let attrs = [
                ("role", a.role.as_deref()),
                ("email", a.email.as_deref()),
                ("phone", a.phone.as_deref()),
            ];
            w.leaf(2, "author", &attrs, a.name.as_deref().unwrap_or(""))?;
        }
        if let Some(l) = &ci.location {
            w.leaf(2, "location", &[], l)?;
        }
        if let Some(c) = &ci.comment {
            w.leaf(2, "comment", &[], c)?;
        }
        w.close(1, "creatorinfo");

        w.open(1, "processinfo", &[])?;
        w.leaf(2, "process", &[], header.process.as_str())?;
        if !header.root_hash.is_empty() {
            w.open(2, "roothash", &[])?;
            w.dir_hashes(3, &header.root_hash)?;
            w.close(2, "roothash");
        }
        if header.ignore_patterns.is_empty() {
            w.indent(2);
            w.raw("<ignore/>\n");
        } else {
            w.open(2, "ignore", &[])?;
            for p in &header.ignore_patterns {
                w.leaf(3, "pattern", &[], p)?;
            }
            w.close(2, "ignore");
        }
        w.close(1, "processinfo");
        w.emit()?;
        Ok(HashListWriter {
            w,
            hashes_open: false,
        })
    }

    /// Writes one `<hash>` or `<directoryhash>` entry.
    pub fn write_entry(&mut self, m: &MediaHash) -> Result<()> {
        if !self.hashes_open {
            self.w.open(1, "hashes", &[])?;
        }
        let r = self.w.media_hash(2, m);
        if r.is_err() {
            // Drop the partial element (and an unsent `<hashes>`) so the
            // next entry starts clean.
            self.w.out.clear();
            return r;
        }
        self.hashes_open = true;
        self.w.emit()
    }

    /// Writes the references and closes the document; returns the sink.
    pub fn finish(mut self, references: &[HashListReference]) -> Result<W> {
        // The schema requires at least one entry when <hashes> is present,
        // so it is only opened by the first entry.
        if self.hashes_open {
            self.w.close(1, "hashes");
        }
        if !references.is_empty() {
            self.w.open(1, "references", &[])?;
            for r in references {
                self.w.open(2, "hashlistreference", &[])?;
                self.w.leaf(3, "path", &[], &r.path)?;
                self.w.leaf(3, "c4", &[], &r.c4)?;
                self.w.close(2, "hashlistreference");
            }
            self.w.close(1, "references");
        }
        self.w.raw("</hashlist>\n");
        self.w.emit()?;
        self.w.sink.flush().map_err(Error::Write)?;
        Ok(self.w.sink)
    }
}

/// Serializes the chain file (`ascmhl_chain.xml`).
pub fn write_chain(entries: &[ChainEntry]) -> Result<Vec<u8>> {
    let mut w = Writer::new(Vec::new());
    w.raw("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    w.raw("<ascmhldirectory xmlns=\"urn:ASC:MHL:DIRECTORY:v2.0\">\n");
    for e in entries {
        let seq = e.sequence_nr.map(|n| n.to_string());
        w.open(1, "hashlist", &[("sequencenr", seq.as_deref())])?;
        w.leaf(2, "path", &[], &e.path)?;
        check_tag(&e.format)?;
        w.leaf(2, &e.format, &[], &e.value)?;
        w.close(1, "hashlist");
    }
    w.raw("</ascmhldirectory>\n");
    w.emit()?;
    Ok(w.sink)
}

fn check_tag(format: &str) -> Result<()> {
    if is_known_format(format) {
        Ok(())
    } else {
        Err(Error::UnsupportedHashFormat(format.to_string()))
    }
}

/// Hash values sorted into schema order (c4, md5, sha1, xxh128, xxh3, xxh64).
fn sorted(hashes: &[HashValue]) -> Result<Vec<&HashValue>> {
    for h in hashes {
        check_tag(&h.format)?;
    }
    let mut v: Vec<&HashValue> = hashes.iter().collect();
    v.sort_by_key(|h| HASH_FORMATS.iter().position(|f| *f == h.format));
    Ok(v)
}

pub(crate) struct Writer<W> {
    /// Pending text of the element being written.
    pub(crate) out: String,
    pub(crate) sink: W,
}

impl<W: io::Write> Writer<W> {
    pub(crate) fn new(sink: W) -> Self {
        Writer {
            out: String::new(),
            sink,
        }
    }

    /// Moves the pending text to the sink.
    pub(crate) fn emit(&mut self) -> Result<()> {
        self.sink
            .write_all(self.out.as_bytes())
            .map_err(Error::Write)?;
        self.out.clear();
        Ok(())
    }

    pub(crate) fn raw(&mut self, s: &str) {
        self.out.push_str(s);
    }

    pub(crate) fn indent(&mut self, level: usize) {
        for _ in 0..level {
            self.out.push_str("  ");
        }
    }

    pub(crate) fn start_tag(&mut self, name: &str, attrs: &[(&str, Option<&str>)]) -> Result<()> {
        self.out.push('<');
        self.out.push_str(name);
        for (k, v) in attrs {
            if let Some(v) = v {
                self.out.push(' ');
                self.out.push_str(k);
                self.out.push_str("=\"");
                escape(&mut self.out, v, true)?;
                self.out.push('"');
            }
        }
        Ok(())
    }

    pub(crate) fn open(
        &mut self,
        level: usize,
        name: &str,
        attrs: &[(&str, Option<&str>)],
    ) -> Result<()> {
        self.indent(level);
        self.start_tag(name, attrs)?;
        self.out.push_str(">\n");
        Ok(())
    }

    pub(crate) fn close(&mut self, level: usize, name: &str) {
        self.indent(level);
        self.out.push_str("</");
        self.out.push_str(name);
        self.out.push_str(">\n");
    }

    pub(crate) fn leaf(
        &mut self,
        level: usize,
        name: &str,
        attrs: &[(&str, Option<&str>)],
        text: &str,
    ) -> Result<()> {
        self.indent(level);
        self.start_tag(name, attrs)?;
        if text.is_empty() {
            self.out.push_str("/>\n");
        } else {
            self.out.push('>');
            escape(&mut self.out, text, false)?;
            self.out.push_str("</");
            self.out.push_str(name);
            self.out.push_str(">\n");
        }
        Ok(())
    }

    fn path(&mut self, level: usize, m: &MediaHash) -> Result<()> {
        let size = if m.is_directory {
            None
        } else {
            m.size.map(|s| s.to_string())
        };
        let cd = m.creation_date.as_ref().map(|t| format_timestamp(t, false));
        let md = m
            .last_modification_date
            .as_ref()
            .map(|t| format_timestamp(t, false));
        self.leaf(
            level,
            "path",
            &[
                ("size", size.as_deref()),
                ("creationdate", cd.as_deref()),
                ("lastmodificationdate", md.as_deref()),
            ],
            &m.path,
        )
    }

    fn hash_value(&mut self, level: usize, h: &HashValue, text: &str) -> Result<()> {
        let date = h.hash_date.as_ref().map(|t| format_timestamp(t, true));
        self.leaf(
            level,
            &h.format,
            &[
                ("action", h.action.map(|a| a.as_str())),
                ("hashdate", date.as_deref()),
            ],
            text,
        )
    }

    fn dir_hashes(&mut self, level: usize, hashes: &[HashValue]) -> Result<()> {
        let hashes = sorted(hashes)?;
        self.open(level, "content", &[])?;
        for h in &hashes {
            self.hash_value(level + 1, h, &h.value)?;
        }
        self.close(level, "content");
        self.open(level, "structure", &[])?;
        for h in &hashes {
            self.hash_value(level + 1, h, h.structure.as_deref().unwrap_or(""))?;
        }
        self.close(level, "structure");
        Ok(())
    }

    fn media_hash(&mut self, level: usize, m: &MediaHash) -> Result<()> {
        if m.is_directory {
            self.open(level, "directoryhash", &[])?;
            self.path(level + 1, m)?;
            self.dir_hashes(level + 1, &m.hashes)?;
            if let Some(p) = &m.previous_path {
                self.leaf(level + 1, "previousPath", &[], p)?;
            }
            self.close(level, "directoryhash");
        } else {
            self.open(level, "hash", &[])?;
            self.path(level + 1, m)?;
            for h in sorted(&m.hashes)? {
                self.hash_value(level + 1, h, &h.value)?;
            }
            if let Some(p) = &m.previous_path {
                self.leaf(level + 1, "previousPath", &[], p)?;
            }
            self.close(level, "hash");
        }
        Ok(())
    }
}

/// Escapes like libxml2: `&<>` in text, plus `"` and tab/CR/LF in attributes.
pub(crate) fn escape(out: &mut String, s: &str, attr: bool) -> Result<()> {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' if attr => out.push_str("&#10;"),
            '\t' if attr => out.push_str("&#9;"),
            '\t' | '\n' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {
                return Err(Error::InvalidXmlText(s.to_string()))
            }
            c => out.push(c),
        }
    }
    Ok(())
}
