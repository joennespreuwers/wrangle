//! An ASC MHL history: the `ascmhl/` folder at a history root, its
//! generations and its chain file.

use crate::c4::C4Tee;
use crate::error::{io_err, Error, Result};
use crate::model::{
    filename_timestamp, ChainEntry, HashAction, HashList, HashListReference, HashValue, MediaHash,
    Timestamp, DEFAULT_IGNORE_PATTERNS,
};
use crate::parse::{parse_chain, parse_hashlist_from};
use crate::write::{write_chain, HashListWriter};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

/// Name of the history folder.
pub const ASCMHL_FOLDER: &str = "ascmhl";
/// Name of the chain file inside the history folder.
pub const CHAIN_FILE: &str = "ascmhl_chain.xml";

/// The largest history file read (a generation or the chain). A card's
/// generation lists a few thousand files in a few MB; this bounds the
/// memory a crafted history can take.
pub const MAX_MHL_FILE: u64 = 256 << 20;

/// Generation numbers above this are refused: the next one must still fit.
const MAX_GENERATION: u32 = 1_000_000;

/// A regular file of at most [`MAX_MHL_FILE`] bytes: not a link, a FIFO or
/// a device, which a crafted card could put in its history folder.
fn check_mhl_file(p: &Path) -> Result<()> {
    let m = fs::symlink_metadata(p).map_err(io_err(p))?;
    if !m.is_file() {
        return Err(Error::Parse(format!(
            "{} is not a regular file",
            p.display()
        )));
    }
    if m.len() > MAX_MHL_FILE {
        return Err(Error::Parse(format!(
            "{} is {} bytes; history files over {MAX_MHL_FILE} bytes are not read",
            p.display(),
            m.len()
        )));
    }
    Ok(())
}

/// One `.mhl` file of a history.
#[derive(Debug, Clone)]
pub struct Generation {
    /// Generation number from the file name (`0001_…` → 1).
    pub number: u32,
    /// File name inside the `ascmhl` folder.
    pub file_name: String,
    /// C4 ID of the file as read from disk.
    pub c4: String,
    pub hash_list: HashList,
}

/// A problem with the chain file or the generation files it lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainIssue {
    /// The `ascmhl` folder has generations but no `ascmhl_chain.xml`.
    MissingChainFile,
    /// The chain lists a generation file that does not exist.
    MissingGeneration { file: String },
    /// A generation file's C4 differs from the chain: it was changed.
    ModifiedGeneration {
        file: String,
        expected: String,
        actual: String,
    },
    /// A generation file that the chain does not list.
    UnchainedGeneration { file: String },
    /// The chain records a hash format other than C4 for this file.
    UnsupportedChainHash { file: String, format: String },
    /// The `ascmhl` folder exists but holds no generation.
    EmptyHistory,
}

/// One hash value recorded for a file in one generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHash {
    /// Generation number (1-based).
    pub generation: u32,
    /// `.mhl` file name of that generation.
    pub generation_file: String,
    /// Path as recorded in that generation (differs from the queried path
    /// when the file was renamed since).
    pub path: String,
    pub format: String,
    pub value: String,
    pub action: Option<HashAction>,
    pub size: Option<u64>,
    pub last_modification_date: Option<Timestamp>,
    pub hash_date: Option<Timestamp>,
    /// True for the file's original ("hero") hashes: the values of the
    /// first entry recorded with action `original`.
    pub is_original: bool,
}

/// A loaded history.
#[derive(Debug, Clone)]
pub struct History {
    root: PathBuf,
    generations: Vec<Generation>,
    chain: Vec<ChainEntry>,
    chain_present: bool,
    /// File path (and previous path) → (generation index, entry index).
    index: HashMap<String, Vec<(u32, u32)>>,
}

/// Splits `NNNN_rest.mhl` into the generation number (4+ digits).
fn generation_number(file_name: &str) -> Option<u32> {
    let stem = file_name.strip_suffix(".mhl")?;
    let digits: &str = stem.split('_').next()?;
    if digits.len() < 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if stem.len() == digits.len() + 1 {
        // "0001_" with an empty rest does not match ascmhl's regex.
        return None;
    }
    digits.parse().ok()
}

impl History {
    /// Loads the history at `root` (the folder that contains `ascmhl/`).
    /// A missing `ascmhl` folder gives an empty history. Generation files
    /// are parsed as streams.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = std::path::absolute(root.as_ref()).map_err(io_err(root.as_ref()))?;
        let dir = root.join(ASCMHL_FOLDER);
        let mut history = History {
            root,
            generations: Vec::new(),
            chain: Vec::new(),
            chain_present: false,
            index: HashMap::new(),
        };
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::Parse(format!(
                    "{} is a link: a history is never followed outside its folder",
                    dir.display()
                )))
            }
            _ => return Ok(history),
        }

        let chain_path = dir.join(CHAIN_FILE);
        if fs::symlink_metadata(&chain_path).is_ok() {
            check_mhl_file(&chain_path)?;
            let data = fs::read(&chain_path).map_err(io_err(&chain_path))?;
            history.chain = parse_chain(&data)?;
            history.chain_present = true;
        }

        for entry in fs::read_dir(&dir).map_err(io_err(&dir))? {
            let entry = entry.map_err(io_err(&dir))?;
            let name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(_) => continue,
            };
            // `._*` AppleDouble files appear when histories travel via FAT/exFAT.
            if name.starts_with("._") || !name.ends_with(".mhl") {
                continue;
            }
            let Some(number) = generation_number(&name) else {
                continue;
            };
            let path = entry.path();
            check_mhl_file(&path)?;
            if number > MAX_GENERATION {
                return Err(Error::Parse(format!(
                    "{}: generation number {number} is too large",
                    path.display()
                )));
            }
            let file = fs::File::open(&path).map_err(io_err(&path))?;
            let mut tee = C4Tee::new(file);
            let hash_list = parse_hashlist_from(BufReader::with_capacity(1 << 16, &mut tee))
                .map_err(|e| match e {
                    Error::Parse(m) => Error::Parse(format!("{}: {m}", path.display())),
                    e => e,
                })?;
            // Hash any trailing bytes the parser did not need.
            io::copy(&mut tee, &mut io::sink()).map_err(io_err(&path))?;
            history.generations.push(Generation {
                number,
                file_name: name,
                c4: tee.c4(),
                hash_list,
            });
        }
        history
            .generations
            .sort_by(|a, b| (a.number, &a.file_name).cmp(&(b.number, &b.file_name)));
        for gi in 0..history.generations.len() {
            history.index_generation(gi);
        }
        Ok(history)
    }

    fn index_generation(&mut self, gi: usize) {
        let entries = &self.generations[gi].hash_list.hashes;
        for (ei, m) in entries.iter().enumerate() {
            if m.is_directory {
                continue;
            }
            let at = (gi as u32, ei as u32);
            self.index.entry(m.path.clone()).or_default().push(at);
            if let Some(prev) = &m.previous_path {
                if prev != &m.path {
                    self.index.entry(prev.clone()).or_default().push(at);
                }
            }
        }
    }

    /// The history root (absolute).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The `ascmhl` folder.
    pub fn ascmhl_dir(&self) -> PathBuf {
        self.root.join(ASCMHL_FOLDER)
    }

    /// Generations, oldest first.
    pub fn generations(&self) -> &[Generation] {
        &self.generations
    }

    pub fn latest(&self) -> Option<&Generation> {
        self.generations.last()
    }

    /// The chain file's entries.
    pub fn chain(&self) -> &[ChainEntry] {
        &self.chain
    }

    pub fn next_generation_number(&self) -> u32 {
        self.generations.last().map_or(1, |g| g.number + 1)
    }

    /// Completes a generation write that was interrupted after the
    /// generation file was moved into place but before the chain listed it
    /// (a crash or power loss in between). The file was complete and flushed
    /// before its rename, so it is chained as it is. Only the newest
    /// generation, numbered right after the chained ones, is completed this
    /// way; any other problem is left for [`History::chain_issues`] to
    /// report. Returns whether the chain was changed.
    pub fn complete_interrupted_write(&mut self) -> Result<bool> {
        let issues = self.chain_issues();
        let unchained: Vec<&str> = issues
            .iter()
            .filter_map(|i| match i {
                ChainIssue::UnchainedGeneration { file } => Some(file.as_str()),
                _ => None,
            })
            .collect();
        let others = issues.iter().any(|i| {
            !matches!(
                i,
                ChainIssue::UnchainedGeneration { .. } | ChainIssue::MissingChainFile
            )
        });
        let Some(last) = self.generations.last() else {
            return Ok(false);
        };
        let chained_max = self
            .generations
            .iter()
            .filter(|g| self.chain.iter().any(|e| e.path == g.file_name))
            .map(|g| g.number)
            .max()
            .unwrap_or(0);
        if others || unchained != [last.file_name.as_str()] || last.number != chained_max + 1 {
            return Ok(false);
        }
        let mut chain = self.chain.clone();
        chain.push(ChainEntry {
            sequence_nr: Some(last.number),
            path: last.file_name.clone(),
            format: "c4".to_string(),
            value: last.c4.clone(),
        });
        let dir = self.ascmhl_dir();
        write_atomic(&dir.join(CHAIN_FILE), &write_chain(&chain)?)?;
        sync_dir(&dir);
        self.chain = chain;
        self.chain_present = true;
        Ok(true)
    }

    /// Checks the chain file against the generation files on disk.
    pub fn chain_issues(&self) -> Vec<ChainIssue> {
        let mut issues = Vec::new();
        if !self.ascmhl_dir().is_dir() {
            return issues;
        }
        if self.generations.is_empty() && self.chain.is_empty() {
            issues.push(ChainIssue::EmptyHistory);
            return issues;
        }
        if !self.chain_present {
            issues.push(ChainIssue::MissingChainFile);
        }
        let by_name: HashMap<&str, &Generation> = self
            .generations
            .iter()
            .map(|g| (g.file_name.as_str(), g))
            .collect();
        for entry in &self.chain {
            match by_name.get(entry.path.as_str()) {
                None => issues.push(ChainIssue::MissingGeneration {
                    file: entry.path.clone(),
                }),
                Some(_) if entry.format != "c4" => issues.push(ChainIssue::UnsupportedChainHash {
                    file: entry.path.clone(),
                    format: entry.format.clone(),
                }),
                Some(g) if g.c4 != entry.value => issues.push(ChainIssue::ModifiedGeneration {
                    file: entry.path.clone(),
                    expected: entry.value.clone(),
                    actual: g.c4.clone(),
                }),
                Some(_) => {}
            }
        }
        for g in &self.generations {
            if !self.chain.iter().any(|e| e.path == g.file_name) {
                issues.push(ChainIssue::UnchainedGeneration {
                    file: g.file_name.clone(),
                });
            }
        }
        issues
    }

    /// Ignore patterns of the latest generation, or the defaults.
    pub fn latest_ignore_patterns(&self) -> Vec<String> {
        match self.latest() {
            Some(g) if !g.hash_list.ignore_patterns.is_empty() => {
                g.hash_list.ignore_patterns.clone()
            }
            _ => DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }

    /// Every recorded file path, under its latest name (renames applied,
    /// as `ascmhl` does when checking completeness). Sorted.
    pub fn recorded_paths(&self) -> Vec<&str> {
        let mut set: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for g in &self.generations {
            for m in &g.hash_list.hashes {
                if m.is_directory {
                    continue;
                }
                if let Some(prev) = &m.previous_path {
                    set.remove(prev.as_str());
                }
                set.insert(&m.path);
            }
        }
        set.into_iter().collect()
    }

    /// All recorded entries for `path` across generations, oldest first,
    /// following renames (`previousPath`) in both directions.
    fn entries_for(&self, path: &str) -> Vec<(u32, &MediaHash)> {
        // Sets, not lists: a crafted history with many duplicate entries must
        // not make this quadratic.
        let mut keys: Vec<&str> = vec![path];
        let mut seen_keys: std::collections::HashSet<&str> = [path].into_iter().collect();
        let mut i = 0;
        let mut at: std::collections::HashSet<(u32, u32)> = Default::default();
        while i < keys.len() {
            if let Some(list) = self.index.get(keys[i]) {
                for &(gi, ei) in list {
                    if !at.insert((gi, ei)) {
                        continue;
                    }
                    let m = &self.generations[gi as usize].hash_list.hashes[ei as usize];
                    for k in std::iter::once(m.path.as_str()).chain(m.previous_path.as_deref()) {
                        if seen_keys.insert(k) {
                            keys.push(k);
                        }
                    }
                }
            }
            i += 1;
        }
        let mut at: Vec<(u32, u32)> = at.into_iter().collect();
        at.sort_unstable();
        at.into_iter()
            .map(|(gi, ei)| {
                let g = &self.generations[gi as usize];
                (gi, &g.hash_list.hashes[ei as usize])
            })
            .collect()
    }

    /// The entry holding the first `original` hashes of `path`, if any.
    pub fn original_entry(&self, path: &str) -> Option<&MediaHash> {
        self.entries_for(path)
            .into_iter()
            .map(|(_, m)| m)
            .find(|m| {
                m.hashes
                    .iter()
                    .any(|h| h.action == Some(HashAction::Original))
            })
    }

    /// Every hash recorded for the file at `path` (`/`-separated, relative
    /// to this history's root) in every generation, oldest first, following
    /// renames. The original ("hero") hashes have `is_original` set.
    ///
    /// Use this to check a source hash against all earlier records, and to
    /// see which formats exist when a new format has to be added.
    pub fn recorded_hashes(&self, path: &str) -> Vec<RecordedHash> {
        let entries = self.entries_for(path);
        let original_at = entries.iter().position(|(_, m)| {
            m.hashes
                .iter()
                .any(|h| h.action == Some(HashAction::Original))
        });
        let mut out = Vec::new();
        for (i, (gi, m)) in entries.iter().enumerate() {
            let g = &self.generations[*gi as usize];
            for h in &m.hashes {
                out.push(RecordedHash {
                    generation: g.number,
                    generation_file: g.file_name.clone(),
                    path: m.path.clone(),
                    format: h.format.clone(),
                    value: h.value.clone(),
                    action: h.action,
                    size: m.size,
                    last_modification_date: m.last_modification_date,
                    hash_date: h.hash_date,
                    is_original: Some(i) == original_at && h.action == Some(HashAction::Original),
                });
            }
        }
        out
    }

    /// The first recorded hash of `path` in `format`.
    pub fn first_hash(&self, path: &str, format: &str) -> Option<&HashValue> {
        self.entries_for(path)
            .into_iter()
            .find_map(|(_, m)| m.hash(format))
    }

    /// The action to record for a newly computed hash, following `ascmhl`:
    /// `original` for a file new to this history, `verified` if it matches
    /// the first recorded value in that format (or the format is new for a
    /// known file), `failed` otherwise.
    pub fn classify(&self, path: &str, format: &str, value: &str) -> HashAction {
        if self.original_entry(path).is_none() {
            return HashAction::Original;
        }
        match self.first_hash(path, format) {
            Some(h) if hash_eq(format, &h.value, value) => HashAction::Verified,
            Some(_) => HashAction::Failed,
            None => HashAction::Verified,
        }
    }

    /// A reference to this history's latest generation, for registering it
    /// as a nested history in the history at `parent_root`.
    pub fn reference_from(&self, parent_root: &Path) -> Result<Option<HashListReference>> {
        let Some(g) = self.latest() else {
            return Ok(None);
        };
        let parent = std::path::absolute(parent_root).map_err(io_err(parent_root))?;
        let rel = self
            .root
            .strip_prefix(&parent)
            .map_err(|_| Error::InvalidPath(self.root.display().to_string()))?;
        let rel = crate::model::mhl_path(rel)?;
        Ok(Some(HashListReference {
            path: format!("{rel}/{ASCMHL_FOLDER}/{}", g.file_name),
            c4: g.c4.clone(),
        }))
    }

    /// The file name the next generation would get:
    /// `NNNN_<folder>_<YYYY-MM-DD_HHMMSS>Z.mhl` (UTC), as `ascmhl` names it.
    pub fn next_file_name(&self, list: &HashList) -> String {
        let folder = self
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{:04}_{}_{}.mhl",
            self.next_generation_number(),
            folder,
            filename_timestamp(&list.creator_info.creation_date)
        )
    }

    /// Starts streaming a new generation. `header` supplies creator info,
    /// process, root hash and ignore patterns; any entries and references it
    /// already holds are written first. Add entries with
    /// [`GenerationWriter::add`], then call [`GenerationWriter::finish`].
    pub fn start_generation(&self, header: HashList) -> Result<GenerationWriter> {
        if !self.generations.is_empty() && !self.chain_present {
            return Err(Error::MissingChain(self.root.clone()));
        }
        let number = self.next_generation_number();
        let file_name = self.next_file_name(&header);
        let dir = self.ascmhl_dir();
        fs::create_dir_all(&dir).map_err(io_err(&dir))?;
        remove_stale_temps(&dir);
        let path = dir.join(&file_name);
        if path.exists() {
            return Err(Error::Io {
                path,
                source: io::Error::from(io::ErrorKind::AlreadyExists),
            });
        }
        let tmp = tmp_path(&path);
        let file = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        let sink = C4Tee::new(BufWriter::with_capacity(1 << 16, file));
        let mut entries = header.hashes.clone();
        let references = header.references.clone();
        let mut list = header;
        list.hashes = Vec::new();
        list.references = Vec::new();
        let writer = match HashListWriter::begin(sink, &list) {
            Ok(w) => w,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let mut gw = GenerationWriter {
            writer: Some(writer),
            list: Some(list),
            references,
            number,
            file_name,
            path,
            tmp,
        };
        for m in entries.drain(..) {
            gw.add(m)?;
        }
        Ok(gw)
    }

    /// Writes `list` as the next generation and appends it to the chain
    /// file. Returns the path of the new `.mhl` file.
    pub fn write_generation(&mut self, list: HashList) -> Result<PathBuf> {
        self.start_generation(list)?.finish(self)
    }
}

/// A generation being written; see [`History::start_generation`].
///
/// The XML goes to a temporary file as entries are added. [`finish`]
/// syncs it, renames it into place and appends it to the chain file.
/// Dropping the writer without finishing removes the temporary file.
///
/// [`finish`]: GenerationWriter::finish
pub struct GenerationWriter {
    writer: Option<HashListWriter<C4Tee<BufWriter<fs::File>>>>,
    /// Header plus the entries written so far (kept for the in-memory
    /// history index after `finish`).
    list: Option<HashList>,
    references: Vec<HashListReference>,
    number: u32,
    file_name: String,
    path: PathBuf,
    tmp: PathBuf,
}

impl GenerationWriter {
    /// Writes one file or directory entry.
    pub fn add(&mut self, entry: MediaHash) -> Result<()> {
        let w = self.writer.as_mut().expect("writer present until finish");
        w.write_entry(&entry).map_err(|e| self.io_ctx(e))?;
        self.list
            .as_mut()
            .expect("list present until finish")
            .hashes
            .push(entry);
        Ok(())
    }

    /// Adds a reference to a nested history's generation.
    pub fn add_reference(&mut self, reference: HashListReference) {
        self.references.push(reference);
    }

    /// The generation number this file will get.
    pub fn number(&self) -> u32 {
        self.number
    }

    /// The final `.mhl` path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn io_ctx(&self, e: Error) -> Error {
        match e {
            Error::Write(source) => Error::Io {
                path: self.tmp.clone(),
                source,
            },
            e => e,
        }
    }

    /// Completes the file, moves it into place, updates the chain file and
    /// adds the generation to `history` (which must be the history this
    /// writer was started from, unchanged since).
    pub fn finish(mut self, history: &mut History) -> Result<PathBuf> {
        if history.next_generation_number() != self.number
            || history.ascmhl_dir() != self.path.parent().unwrap_or(Path::new(""))
        {
            return Err(Error::StaleGeneration(self.number));
        }
        let writer = self.writer.take().expect("writer present until finish");
        let tee = writer
            .finish(&self.references)
            .map_err(|e| self.io_ctx(e))?;
        let c4 = tee.c4();
        let file = tee
            .inner
            .into_inner()
            .map_err(|e| self.io_ctx(Error::Write(e.into_error())))?;
        file.sync_all().map_err(io_err(&self.tmp))?;
        drop(file);
        fs::rename(&self.tmp, &self.path).map_err(io_err(&self.path))?;

        let mut chain = history.chain.clone();
        chain.push(ChainEntry {
            sequence_nr: Some(self.number),
            path: self.file_name.clone(),
            format: "c4".to_string(),
            value: c4.clone(),
        });
        let dir = history.ascmhl_dir();
        write_atomic(&dir.join(CHAIN_FILE), &write_chain(&chain)?)?;
        sync_dir(&dir);

        let mut list = self.list.take().expect("list present until finish");
        list.references = std::mem::take(&mut self.references);
        history.chain = chain;
        history.chain_present = true;
        history.generations.push(Generation {
            number: self.number,
            file_name: self.file_name.clone(),
            c4,
            hash_list: list,
        });
        history.index_generation(history.generations.len() - 1);
        Ok(self.path.clone())
    }
}

impl Drop for GenerationWriter {
    fn drop(&mut self) {
        if self.writer.take().is_some() {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Finds the history responsible for `path` (`/`-separated, relative to
/// `root`): the deepest folder on the path, `root` included, that holds an
/// `ascmhl` folder. Returns that history root and the path relative to it,
/// or `None` if no folder on the way has a history.
pub fn locate_history(root: &Path, path: &str) -> Option<(PathBuf, String)> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // The last component is the file itself.
    for depth in (0..parts.len()).rev() {
        let dir = crate::model::local_path(root, &parts[..depth].join("/"))?;
        if dir.join(ASCMHL_FOLDER).is_dir() {
            return Some((dir, parts[depth..].join("/")));
        }
    }
    None
}

/// Every hash recorded for `path` in the history responsible for it under
/// `root` (nested histories included). See [`History::recorded_hashes`].
/// For many lookups, open the [`History`] once instead.
pub fn lookup_recorded_hashes(root: &Path, path: &str) -> Result<Vec<RecordedHash>> {
    match locate_history(root, path) {
        Some((dir, rel)) => Ok(History::open(dir)?.recorded_hashes(&rel)),
        None => Ok(Vec::new()),
    }
}

/// Compares hash strings: hex case-insensitively, C4 exactly.
pub(crate) fn hash_eq(format: &str, a: &str, b: &str) -> bool {
    if format == "c4" {
        a.trim() == b.trim()
    } else {
        a.trim().eq_ignore_ascii_case(b.trim())
    }
}

/// Temp files of a write that was interrupted (`*.mhl.tmp`, the chain's
/// `.tmp`): only this crate makes them, and a new write is starting.
fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let n = name.to_string_lossy();
        if n.ends_with(".mhl.tmp") || n == format!("{CHAIN_FILE}.tmp") {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    path.with_file_name(tmp_name)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    {
        let mut f = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        f.write_all(bytes).map_err(io_err(&tmp))?;
        f.sync_all().map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, path).map_err(io_err(path))
}

pub(crate) fn sync_dir(_dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(_dir) {
        let _ = d.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_numbers() {
        assert_eq!(
            generation_number("0001_A001_2026-12-03_124034Z.mhl"),
            Some(1)
        );
        assert_eq!(generation_number("12345_x.mhl"), Some(12345));
        assert_eq!(generation_number("0002.mhl"), Some(2));
        assert_eq!(generation_number("001_x.mhl"), None);
        assert_eq!(generation_number("0001_.mhl"), None);
        assert_eq!(generation_number("abcd_x.mhl"), None);
        assert_eq!(generation_number("ascmhl_chain.xml"), None);
    }
}
