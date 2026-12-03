//! An ASC MHL history: the `ascmhl/` folder at a history root, its
//! generations and its chain file.

use crate::c4::c4_of_bytes;
use crate::error::{io_err, Error, Result};
use crate::model::{
    filename_timestamp, ChainEntry, HashAction, HashList, HashListReference, HashValue, MediaHash,
    DEFAULT_IGNORE_PATTERNS,
};
use crate::parse::{parse_chain, parse_hashlist};
use crate::write::{write_chain, write_hashlist};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Name of the history folder.
pub const ASCMHL_FOLDER: &str = "ascmhl";
/// Name of the chain file inside the history folder.
pub const CHAIN_FILE: &str = "ascmhl_chain.xml";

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

/// A loaded history.
#[derive(Debug, Clone)]
pub struct History {
    root: PathBuf,
    generations: Vec<Generation>,
    chain: Vec<ChainEntry>,
    chain_present: bool,
}

/// Splits `NNNN_rest.mhl` into the generation number (4+ digits).
fn generation_number(file_name: &str) -> Option<u32> {
    let stem = file_name.strip_suffix(".mhl")?;
    let digits: &str = stem.split('_').next()?;
    if digits.len() < 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if stem.len() > digits.len() && stem.len() == digits.len() + 1 {
        // "0001_" with an empty rest does not match ascmhl's regex.
        return None;
    }
    digits.parse().ok()
}

impl History {
    /// Loads the history at `root` (the folder that contains `ascmhl/`).
    /// A missing `ascmhl` folder gives an empty history.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = std::path::absolute(root.as_ref()).map_err(io_err(root.as_ref()))?;
        let dir = root.join(ASCMHL_FOLDER);
        let mut history = History {
            root,
            generations: Vec::new(),
            chain: Vec::new(),
            chain_present: false,
        };
        if !dir.is_dir() {
            return Ok(history);
        }

        let chain_path = dir.join(CHAIN_FILE);
        if chain_path.is_file() {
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
            if !path.is_file() {
                continue;
            }
            let data = fs::read(&path).map_err(io_err(&path))?;
            let c4 = c4_of_bytes(&data);
            let hash_list = parse_hashlist(&data).map_err(|e| match e {
                Error::Parse(m) => Error::Parse(format!("{}: {m}", path.display())),
                e => e,
            })?;
            history.generations.push(Generation {
                number,
                file_name: name,
                c4,
                hash_list,
            });
        }
        history
            .generations
            .sort_by(|a, b| (a.number, &a.file_name).cmp(&(b.number, &b.file_name)));
        Ok(history)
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

    /// Checks the chain file against the generation files on disk.
    pub fn chain_issues(&self) -> Vec<ChainIssue> {
        let mut issues = Vec::new();
        let dir_exists = self.ascmhl_dir().is_dir();
        if !dir_exists {
            return issues;
        }
        if self.generations.is_empty() && self.chain.is_empty() {
            issues.push(ChainIssue::EmptyHistory);
            return issues;
        }
        if !self.chain_present {
            issues.push(ChainIssue::MissingChainFile);
        }
        for entry in &self.chain {
            let gen = self.generations.iter().find(|g| g.file_name == entry.path);
            match gen {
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

    /// All recorded entries for `path` across generations, oldest first,
    /// following renames (`previousPath`).
    fn entries_for<'a>(&'a self, path: &str) -> Vec<&'a MediaHash> {
        let mut keys: Vec<&str> = vec![path];
        for g in &self.generations {
            for m in &g.hash_list.hashes {
                if m.path == path {
                    if let Some(prev) = &m.previous_path {
                        if !keys.contains(&prev.as_str()) {
                            keys.push(prev);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for g in &self.generations {
            for m in &g.hash_list.hashes {
                if !m.is_directory
                    && (keys.contains(&m.path.as_str())
                        || m.previous_path
                            .as_deref()
                            .is_some_and(|p| keys.contains(&p)))
                {
                    out.push(m);
                }
            }
        }
        out
    }

    /// The entry holding the first `original` hashes of `path`, if any.
    pub fn original_entry(&self, path: &str) -> Option<&MediaHash> {
        self.entries_for(path).into_iter().find(|m| {
            m.hashes
                .iter()
                .any(|h| h.action == Some(HashAction::Original))
        })
    }

    /// The first recorded hash of `path` in `format`.
    pub fn first_hash(&self, path: &str, format: &str) -> Option<&HashValue> {
        self.entries_for(path)
            .into_iter()
            .find_map(|m| m.hash(format))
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

    /// Writes `list` as the next generation and appends it to the chain
    /// file. Both files are written to a temporary name, synced, then
    /// renamed into place. Returns the path of the new `.mhl` file.
    pub fn write_generation(&mut self, list: HashList) -> Result<PathBuf> {
        if !self.generations.is_empty() && !self.chain_present {
            return Err(Error::MissingChain(self.root.clone()));
        }
        let bytes = write_hashlist(&list)?;
        let c4 = c4_of_bytes(&bytes);
        let number = self.next_generation_number();
        let file_name = self.next_file_name(&list);

        let dir = self.ascmhl_dir();
        fs::create_dir_all(&dir).map_err(io_err(&dir))?;
        let path = dir.join(&file_name);
        if path.exists() {
            return Err(Error::Io {
                path,
                source: std::io::Error::from(std::io::ErrorKind::AlreadyExists),
            });
        }
        write_atomic(&path, &bytes)?;

        let mut chain = self.chain.clone();
        chain.push(ChainEntry {
            sequence_nr: Some(number),
            path: file_name.clone(),
            format: "c4".to_string(),
            value: c4.clone(),
        });
        let chain_bytes = write_chain(&chain)?;
        write_atomic(&dir.join(CHAIN_FILE), &chain_bytes)?;
        sync_dir(&dir);

        self.chain = chain;
        self.chain_present = true;
        self.generations.push(Generation {
            number,
            file_name,
            c4,
            hash_list: list,
        });
        Ok(path)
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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    {
        let mut f = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        f.write_all(bytes).map_err(io_err(&tmp))?;
        f.sync_all().map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, path).map_err(io_err(path))
}

fn sync_dir(_dir: &Path) {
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
