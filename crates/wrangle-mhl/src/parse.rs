//! Streaming parsers for `.mhl` files and `ascmhl_chain.xml`.
//!
//! Namespace prefixes are ignored (only local names count), unknown
//! elements are skipped, and `<metadata>` subtrees are ignored, matching
//! the `ascmhl` reference parser.

use crate::error::{Error, Result};
use crate::model::{
    is_known_format, parse_timestamp, Author, ChainEntry, CreatorInfo, HashAction, HashList,
    HashListReference, HashValue, MediaHash, ProcessType, Timestamp, Tool,
};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::io::BufRead;

pub(crate) fn perr(e: impl std::fmt::Display) -> Error {
    Error::Parse(e.to_string())
}

fn local(name: &[u8]) -> Result<String> {
    let n = std::str::from_utf8(name).map_err(perr)?;
    Ok(n.rsplit(':').next().unwrap_or(n).to_string())
}

fn attrs(e: &BytesStart<'_>) -> Result<Vec<(String, String)>> {
    let mut v = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(perr)?;
        let key = local(a.key.as_ref())?;
        let value = a.unescape_value().map_err(perr)?.into_owned();
        v.push((key, value));
    }
    Ok(v)
}

pub(crate) fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn opt_ts(attrs: &[(String, String)], key: &str) -> Result<Option<Timestamp>> {
    attr(attrs, key).map(parse_timestamp).transpose()
}

/// The longest text inside one element (`ascmhl` refuses more than 10 MB
/// too). Values in an MHL are paths, hashes and short descriptions.
const MAX_TEXT: usize = 10 << 20;

fn check_text(t: &str) -> Result<()> {
    if t.len() > MAX_TEXT {
        return Err(Error::Parse(format!(
            "an element holds more than {MAX_TEXT} bytes of text"
        )));
    }
    Ok(())
}

/// A tiny event pump: yields (start|end, local name, attributes, text).
pub(crate) enum Ev {
    Start(String, Vec<(String, String)>),
    /// End of an element, with the text collected directly inside it.
    End(String, String),
}

pub(crate) struct Pump<R> {
    reader: Reader<R>,
    buf: Vec<u8>,
    text: String,
    pending_end: Option<String>,
    depth: usize,
}

impl<R: BufRead> Pump<R> {
    pub(crate) fn new(input: R) -> Self {
        let mut reader = Reader::from_reader(input);
        reader.config_mut().trim_text(false);
        Pump {
            reader,
            buf: Vec::new(),
            text: String::new(),
            pending_end: None,
            depth: 0,
        }
    }

    pub(crate) fn next(&mut self) -> Result<Option<Ev>> {
        if let Some(name) = self.pending_end.take() {
            self.depth = self.depth.saturating_sub(1);
            return Ok(Some(Ev::End(name, String::new())));
        }
        loop {
            self.buf.clear();
            match self.reader.read_event_into(&mut self.buf).map_err(perr)? {
                Event::Start(e) => {
                    self.text.clear();
                    self.depth += 1;
                    if self.depth > 64 {
                        return Err(Error::Parse("nesting too deep".into()));
                    }
                    return Ok(Some(Ev::Start(local(e.name().as_ref())?, attrs(&e)?)));
                }
                Event::Empty(e) => {
                    self.text.clear();
                    self.depth += 1;
                    let name = local(e.name().as_ref())?;
                    self.pending_end = Some(name.clone());
                    return Ok(Some(Ev::Start(name, attrs(&e)?)));
                }
                Event::End(e) => {
                    self.depth = self.depth.saturating_sub(1);
                    let text = std::mem::take(&mut self.text);
                    return Ok(Some(Ev::End(local(e.name().as_ref())?, text)));
                }
                Event::Text(t) => {
                    self.text.push_str(&t.unescape().map_err(perr)?);
                    check_text(&self.text)?;
                }
                Event::CData(t) => {
                    self.text
                        .push_str(std::str::from_utf8(&t.into_inner()).map_err(perr)?);
                    check_text(&self.text)?;
                }
                Event::Eof => {
                    if self.depth != 0 {
                        return Err(Error::Parse("unexpected end of document".into()));
                    }
                    return Ok(None);
                }
                Event::DocType(_) => {
                    return Err(Error::Parse("DOCTYPE is not allowed".into()));
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct CreatorBuilder {
    creation_date: Option<Timestamp>,
    hostname: Option<String>,
    tool: Option<Tool>,
    authors: Vec<Author>,
    location: Option<String>,
    comment: Option<String>,
}

/// Parses the bytes of one `.mhl` file.
pub fn parse_hashlist(data: &[u8]) -> Result<HashList> {
    parse_hashlist_from(data)
}

/// Parses an `.mhl` file from a stream, without loading it whole.
pub fn parse_hashlist_from<R: BufRead>(input: R) -> Result<HashList> {
    let mut p = Pump::new(input);
    let mut stack: Vec<String> = Vec::new();
    // Attributes of the open elements, parallel to `stack`.
    let mut attr_stack: Vec<Vec<(String, String)>> = Vec::new();

    let mut creator = CreatorBuilder::default();
    let mut process: Option<ProcessType> = None;
    let mut root_hash: Vec<HashValue> = Vec::new();
    let mut ignore: Vec<String> = Vec::new();
    let mut hashes: Vec<MediaHash> = Vec::new();
    let mut references: Vec<HashListReference> = Vec::new();
    let mut cur: Option<MediaHash> = None;
    let mut cur_ref: (Option<String>, Option<String>) = (None, None);
    let mut seen_root = false;

    while let Some(ev) = p.next()? {
        match ev {
            Ev::Start(name, a) => {
                if stack.is_empty() {
                    if name != "hashlist" || seen_root {
                        return Err(Error::Parse(format!("unexpected root element <{name}>")));
                    }
                    seen_root = true;
                }
                let parent = stack.last().map(String::as_str);
                if parent == Some("hashes") && (name == "hash" || name == "directoryhash") {
                    cur = Some(MediaHash {
                        path: String::new(),
                        is_directory: name == "directoryhash",
                        size: None,
                        creation_date: None,
                        last_modification_date: None,
                        hashes: Vec::new(),
                        previous_path: None,
                    });
                }
                if parent == Some("references") && name == "hashlistreference" {
                    cur_ref = (None, None);
                }
                stack.push(name);
                attr_stack.push(a);
            }
            Ev::End(name, text) => {
                let a = attr_stack.pop().unwrap_or_default();
                stack.pop();
                if stack.iter().any(|s| s == "metadata") || name == "metadata" {
                    continue;
                }
                let ctx: Vec<&str> = stack.iter().map(String::as_str).collect();
                match (ctx.as_slice(), name.as_str()) {
                    (["hashlist", "creatorinfo"], "creationdate") => {
                        creator.creation_date = Some(parse_timestamp(&text)?)
                    }
                    (["hashlist", "creatorinfo"], "hostname") => creator.hostname = Some(text),
                    (["hashlist", "creatorinfo"], "tool") => {
                        creator.tool = Some(Tool {
                            name: text,
                            version: attr(&a, "version").map(str::to_string),
                        })
                    }
                    (["hashlist", "creatorinfo"], "author") => creator.authors.push(Author {
                        name: Some(text).filter(|t| !t.is_empty()),
                        email: attr(&a, "email").map(str::to_string),
                        phone: attr(&a, "phone").map(str::to_string),
                        role: attr(&a, "role").map(str::to_string),
                    }),
                    (["hashlist", "creatorinfo"], "location") => creator.location = Some(text),
                    (["hashlist", "creatorinfo"], "comment") => creator.comment = Some(text),
                    (["hashlist", "processinfo"], "process") => {
                        process = Some(ProcessType::parse(&text)?)
                    }
                    (["hashlist", "processinfo", "ignore"], "pattern") => ignore.push(text),
                    (["hashlist", "processinfo", "roothash", part], fmt)
                        if is_known_format(fmt) =>
                    {
                        dir_value(&mut root_hash, part, fmt, text, &a)?
                    }
                    (["hashlist", "hashes", _], "path") => {
                        let m = cur.as_mut().ok_or_else(|| perr("stray <path>"))?;
                        m.path = text;
                        m.size = attr(&a, "size")
                            .map(|s| s.trim().parse::<u64>())
                            .transpose()
                            .map_err(|e| perr(format!("bad size: {e}")))?;
                        m.creation_date = opt_ts(&a, "creationdate")?;
                        m.last_modification_date = opt_ts(&a, "lastmodificationdate")?;
                    }
                    (["hashlist", "hashes", _], "previousPath") => {
                        cur.as_mut()
                            .ok_or_else(|| perr("stray <previousPath>"))?
                            .previous_path = Some(text)
                    }
                    (["hashlist", "hashes", "hash"], fmt) if is_known_format(fmt) => {
                        let m = cur.as_mut().ok_or_else(|| perr("stray hash value"))?;
                        m.hashes.push(hash_value(fmt, text, &a)?);
                    }
                    (["hashlist", "hashes", "directoryhash", part], fmt)
                        if is_known_format(fmt) =>
                    {
                        let m = cur.as_mut().ok_or_else(|| perr("stray hash value"))?;
                        dir_value(&mut m.hashes, part, fmt, text, &a)?;
                    }
                    (["hashlist", "hashes"], "hash" | "directoryhash") => {
                        let m = cur.take().ok_or_else(|| perr("stray </hash>"))?;
                        if m.path.is_empty() {
                            return Err(perr("hash entry without <path>"));
                        }
                        hashes.push(m);
                    }
                    (["hashlist", "references", "hashlistreference"], "path") => {
                        cur_ref.0 = Some(text)
                    }
                    (["hashlist", "references", "hashlistreference"], "c4") => {
                        cur_ref.1 = Some(text.trim().to_string())
                    }
                    (["hashlist", "references"], "hashlistreference") => {
                        match std::mem::take(&mut cur_ref) {
                            (Some(path), Some(c4)) => {
                                references.push(HashListReference { path, c4 })
                            }
                            _ => return Err(perr("incomplete <hashlistreference>")),
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if !seen_root {
        return Err(perr("no <hashlist> element"));
    }

    let creator_info = CreatorInfo {
        creation_date: creator
            .creation_date
            .ok_or_else(|| perr("missing <creationdate>"))?,
        hostname: creator.hostname.unwrap_or_default(),
        tool: creator.tool.ok_or_else(|| perr("missing <tool>"))?,
        authors: creator.authors,
        location: creator.location,
        comment: creator.comment,
    };
    Ok(HashList {
        creator_info,
        process: process.ok_or_else(|| perr("missing <process>"))?,
        root_hash,
        ignore_patterns: ignore,
        hashes,
        references,
    })
}

fn hash_value(fmt: &str, text: String, a: &[(String, String)]) -> Result<HashValue> {
    Ok(HashValue {
        format: fmt.to_string(),
        value: text.trim().to_string(),
        structure: None,
        action: attr(a, "action").map(HashAction::parse).transpose()?,
        hash_date: opt_ts(a, "hashdate")?,
    })
}

/// Records a `<content>` or `<structure>` value of a directory/root hash.
fn dir_value(
    values: &mut Vec<HashValue>,
    part: &str,
    fmt: &str,
    text: String,
    a: &[(String, String)],
) -> Result<()> {
    match part {
        "content" => values.push(hash_value(fmt, text, a)?),
        "structure" => match values.iter_mut().find(|v| v.format == fmt) {
            Some(v) => v.structure = Some(text.trim().to_string()),
            None => {
                let mut v = hash_value(fmt, String::new(), a)?;
                v.structure = Some(text.trim().to_string());
                values.push(v);
            }
        },
        _ => {}
    }
    Ok(())
}

/// Parses the bytes of `ascmhl_chain.xml`.
pub fn parse_chain(data: &[u8]) -> Result<Vec<ChainEntry>> {
    let mut p = Pump::new(data);
    let mut stack: Vec<String> = Vec::new();
    let mut entries = Vec::new();
    let mut seq: Option<u32> = None;
    let mut path: Option<String> = None;
    let mut hash: Option<(String, String)> = None;
    let mut seen_root = false;

    while let Some(ev) = p.next()? {
        match ev {
            Ev::Start(name, a) => {
                if stack.is_empty() {
                    if name != "ascmhldirectory" || seen_root {
                        return Err(Error::Parse(format!("unexpected root element <{name}>")));
                    }
                    seen_root = true;
                }
                if stack.len() == 1 && name == "hashlist" {
                    seq = attr(&a, "sequencenr")
                        .map(|s| s.trim().parse::<u32>())
                        .transpose()
                        .map_err(|e| perr(format!("bad sequencenr: {e}")))?;
                    path = None;
                    hash = None;
                }
                stack.push(name);
            }
            Ev::End(name, text) => {
                stack.pop();
                match (stack.len(), name.as_str()) {
                    (2, "path") => path = Some(text),
                    (2, fmt) if is_known_format(fmt) => {
                        hash = Some((fmt.to_string(), text.trim().to_string()))
                    }
                    (1, "hashlist") => match (path.take(), hash.take()) {
                        (Some(path), Some((format, value))) => entries.push(ChainEntry {
                            sequence_nr: seq,
                            path,
                            format,
                            value,
                        }),
                        _ => return Err(perr("incomplete chain <hashlist>")),
                    },
                    _ => {}
                }
            }
        }
    }
    if !seen_root {
        return Err(perr("no <ascmhldirectory> element"));
    }
    Ok(entries)
}
