//! Verifying a folder against its ASC MHL history (and nested histories).

use crate::c4::c4_of_file;
use crate::error::{io_err, Error, Result};
use crate::history::{hash_eq, ChainIssue, History, ASCMHL_FOLDER};
use crate::ignore::IgnoreSpec;
use crate::model::{local_path, HashAction};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

/// Computes the hash of a file in a given format.
///
/// Returns `Ok(None)` when the format is not supported; the verifier then
/// tries the file's next recorded format. An error is recorded for that file
/// and the verification goes on, except [`io::ErrorKind::Interrupted`]: that
/// ends the whole verification with [`Error::Io`] (a requested stop).
pub type HashFn<'a> = dyn FnMut(&Path, &str) -> io::Result<Option<String>> + 'a;

/// Computes several hash formats of a file at once (one read): one result
/// per requested format, `None` for a format it does not support. Errors as
/// for [`HashFn`].
pub type MultiHashFn<'a> = dyn FnMut(&Path, &[&str]) -> io::Result<Vec<Option<String>>> + 'a;

/// Options for [`verify`].
#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    /// Extra ignore patterns on top of each history's own.
    pub extra_ignore: Vec<String>,
}

/// A file whose size differs from the recorded size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeMismatch {
    pub path: String,
    pub expected: u64,
    pub actual: u64,
}

/// A file whose hash differs from its original hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashMismatch {
    pub path: String,
    pub format: String,
    pub expected: String,
    pub actual: String,
}

/// A file that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
    pub path: String,
    pub message: String,
}

/// A chain problem in one (possibly nested) history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryChainIssue {
    /// History root relative to the verified root (`""` for the top).
    pub history: String,
    pub issue: ChainIssue,
}

/// A broken `<hashlistreference>` to a nested history's generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceIssue {
    Missing {
        history: String,
        path: String,
    },
    Modified {
        history: String,
        path: String,
        expected: String,
        actual: String,
    },
}

/// Result of [`verify`]. All paths are `/`-separated and relative to the
/// verified root.
#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    /// Histories that were checked (`""` is the top one).
    pub histories: Vec<String>,
    /// Files whose content hash matched.
    pub verified: Vec<String>,
    /// Files recorded in a history but absent on disk (not ignored).
    pub missing: Vec<String>,
    /// Files on disk with no original hash in any history (not ignored).
    pub new_files: Vec<String>,
    pub size_mismatches: Vec<SizeMismatch>,
    pub hash_mismatches: Vec<HashMismatch>,
    /// Files with no recorded format the hash function supports.
    pub unverifiable: Vec<String>,
    pub read_errors: Vec<ReadError>,
    pub chain_issues: Vec<HistoryChainIssue>,
    pub reference_issues: Vec<ReferenceIssue>,
    /// False for [`verify_structure`]: contents were not hashed.
    pub contents_checked: bool,
}

impl VerifyReport {
    /// True when nothing is missing, new, mismatched, unreadable,
    /// unverifiable or tampered with.
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty()
            && self.new_files.is_empty()
            && self.size_mismatches.is_empty()
            && self.hash_mismatches.is_empty()
            && self.unverifiable.is_empty()
            && self.read_errors.is_empty()
            && self.chain_issues.is_empty()
            && self.reference_issues.is_empty()
    }
}

/// Verifies every file under `root` against the history in `root/ascmhl`
/// and any nested histories, hashing contents with `hasher`.
///
/// Each file is checked against every `original` hash recorded for it in a
/// format `hasher` supports (stricter than `ascmhl`, which checks the first):
/// a wrong MD5 next to a right xxHash is a mismatch. `hasher` is called once
/// per format; [`verify_multi`] reads each file once.
pub fn verify<F>(
    root: impl AsRef<Path>,
    opts: &VerifyOptions,
    mut hasher: F,
) -> Result<VerifyReport>
where
    F: FnMut(&Path, &str) -> io::Result<Option<String>>,
{
    let mut multi = |p: &Path, formats: &[&str]| -> io::Result<Vec<Option<String>>> {
        formats.iter().map(|f| hasher(p, f)).collect()
    };
    run(root.as_ref(), opts, Some(&mut multi))
}

/// [`verify`] with a hasher that computes all of a file's formats at once.
pub fn verify_multi<F>(
    root: impl AsRef<Path>,
    opts: &VerifyOptions,
    mut hasher: F,
) -> Result<VerifyReport>
where
    F: FnMut(&Path, &[&str]) -> io::Result<Vec<Option<String>>>,
{
    run(root.as_ref(), opts, Some(&mut hasher))
}

/// Like [`verify`] but without reading file contents: checks presence,
/// sizes, ignore rules, the chain and nested-history references.
pub fn verify_structure(root: impl AsRef<Path>, opts: &VerifyOptions) -> Result<VerifyReport> {
    run(root.as_ref(), opts, None)
}

fn run(
    root: &Path,
    opts: &VerifyOptions,
    hasher: Option<&mut MultiHashFn<'_>>,
) -> Result<VerifyReport> {
    let root = std::path::absolute(root).map_err(io_err(root))?;
    let history = History::open(&root)?;
    if history.generations().is_empty() {
        return Err(Error::NoHistory(root));
    }
    let mut report = VerifyReport {
        contents_checked: hasher.is_some(),
        ..Default::default()
    };
    let mut ctx = Ctx {
        opts,
        hasher,
        report: &mut report,
    };
    ctx.verify_history(history, "")?;
    let r = &mut report;
    r.missing.sort();
    r.new_files.sort();
    r.verified.sort();
    r.unverifiable.sort();
    Ok(report)
}

struct Ctx<'a, 'h> {
    opts: &'a VerifyOptions,
    hasher: Option<&'a mut MultiHashFn<'h>>,
    report: &'a mut VerifyReport,
}

fn join(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}{rel}")
    }
}

impl Ctx<'_, '_> {
    /// Verifies one history; `prefix` is its root relative to the top root
    /// (`""` or ending in `/`). Returns the files seen, relative to its root.
    fn verify_history(&mut self, history: History, prefix: &str) -> Result<HashSet<String>> {
        let label = prefix.trim_end_matches('/').to_string();
        self.report.histories.push(label.clone());
        for issue in history.chain_issues() {
            self.report.chain_issues.push(HistoryChainIssue {
                history: label.clone(),
                issue,
            });
        }

        let mut patterns = history.latest_ignore_patterns();
        patterns.extend(self.opts.extra_ignore.iter().cloned());
        let ignore = IgnoreSpec::new(patterns)?;

        let mut seen = HashSet::new();
        let root = history.root().to_path_buf();
        self.walk(&history, &ignore, &root, "", prefix, &mut seen)?;

        // Missing: recorded files (following renames) not seen and not ignored.
        let recorded = history.recorded_paths();
        for path in recorded {
            if !seen.contains(path) && !ignore.is_ignored(path, false) {
                self.report.missing.push(join(prefix, path));
            }
        }

        // References to nested generations.
        for g in history.generations() {
            for r in &g.hash_list.references {
                let file = local_path(history.root(), &r.path);
                let Some(file) = file.filter(|f| f.is_file()) else {
                    self.report.reference_issues.push(ReferenceIssue::Missing {
                        history: label.clone(),
                        path: r.path.clone(),
                    });
                    continue;
                };
                let actual = c4_of_file(&file).map_err(io_err(&file))?;
                if actual != r.c4 {
                    self.report.reference_issues.push(ReferenceIssue::Modified {
                        history: label.clone(),
                        path: r.path.clone(),
                        expected: r.c4.clone(),
                        actual,
                    });
                }
            }
        }
        Ok(seen)
    }

    fn walk(
        &mut self,
        history: &History,
        ignore: &IgnoreSpec,
        dir: &Path,
        rel_dir: &str,
        prefix: &str,
        seen: &mut HashSet<String>,
    ) -> Result<()> {
        let mut entries: Vec<(String, fs::DirEntry)> = Vec::new();
        for e in fs::read_dir(dir).map_err(io_err(dir))? {
            let e = e.map_err(io_err(dir))?;
            match e.file_name().into_string() {
                Ok(name) => entries.push((name, e)),
                Err(name) => self.report.read_errors.push(ReadError {
                    path: join(prefix, &format!("{rel_dir}{}", name.to_string_lossy())),
                    message: "file name is not valid UTF-8".into(),
                }),
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, entry) in entries {
            let rel = format!("{rel_dir}{name}");
            let path = entry.path();
            let ft = entry.file_type().map_err(io_err(&path))?;
            // Follow symlinks for the file/dir test, like os.path.isdir.
            let is_dir = path.is_dir();
            if rel_dir.is_empty() && name == ASCMHL_FOLDER && is_dir {
                continue;
            }
            if ignore.is_ignored(&rel, is_dir) {
                continue;
            }
            if is_dir {
                if ft.is_symlink() {
                    continue; // not descended, like ascmhl
                }
                if path.join(ASCMHL_FOLDER).is_dir() {
                    let child = History::open(&path)?;
                    let child_prefix = format!("{prefix}{rel}/");
                    let child_seen = self.verify_history(child, &child_prefix)?;
                    for s in child_seen {
                        seen.insert(format!("{rel}/{s}"));
                    }
                    continue;
                }
                self.walk(history, ignore, &path, &format!("{rel}/"), prefix, seen)?;
                continue;
            }
            seen.insert(rel.clone());
            self.check_file(history, &path, &rel, prefix)?;
        }
        Ok(())
    }

    fn check_file(
        &mut self,
        history: &History,
        path: &Path,
        rel: &str,
        prefix: &str,
    ) -> Result<()> {
        let shown = join(prefix, rel);
        let Some(entry) = history.original_entry(rel) else {
            self.report.new_files.push(shown);
            return Ok(());
        };
        if let Some(expected) = entry.size {
            match fs::metadata(path) {
                Ok(md) if md.len() != expected => {
                    self.report.size_mismatches.push(SizeMismatch {
                        path: shown,
                        expected,
                        actual: md.len(),
                    });
                    return Ok(());
                }
                Ok(_) => {}
                Err(e) => {
                    self.report.read_errors.push(ReadError {
                        path: shown,
                        message: e.to_string(),
                    });
                    return Ok(());
                }
            }
        }
        let Some(hasher) = self.hasher.as_mut() else {
            return Ok(());
        };
        let originals: Vec<_> = entry
            .hashes
            .iter()
            .filter(|h| h.action == Some(HashAction::Original))
            .collect();
        let formats: Vec<&str> = originals.iter().map(|h| h.format.as_str()).collect();
        let results = match hasher(path, &formats) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(io_err(path)(e)),
            Err(e) => {
                self.report.read_errors.push(ReadError {
                    path: shown,
                    message: e.to_string(),
                });
                return Ok(());
            }
        };
        let mut checked = false;
        for (h, actual) in originals.iter().zip(results) {
            let Some(actual) = actual else { continue };
            checked = true;
            if !hash_eq(&h.format, &h.value, &actual) {
                self.report.hash_mismatches.push(HashMismatch {
                    path: shown,
                    format: h.format.clone(),
                    expected: h.value.clone(),
                    actual,
                });
                return Ok(());
            }
        }
        if checked {
            self.report.verified.push(shown);
            return Ok(());
        }
        self.report.unverifiable.push(shown);
        Ok(())
    }
}

impl fmt::Display for ChainIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainIssue::MissingChainFile => write!(f, "ascmhl_chain.xml is missing"),
            ChainIssue::MissingGeneration { file } => {
                write!(f, "generation {file} listed in the chain is missing")
            }
            ChainIssue::ModifiedGeneration {
                file,
                expected,
                actual,
            } => write!(
                f,
                "generation {file} was modified (chain c4 {expected}, file c4 {actual})"
            ),
            ChainIssue::UnchainedGeneration { file } => {
                write!(f, "generation {file} is not listed in the chain")
            }
            ChainIssue::UnsupportedChainHash { file, format } => {
                write!(f, "chain entry for {file} uses unsupported hash {format}")
            }
            ChainIssue::EmptyHistory => write!(f, "ascmhl folder holds no generation"),
        }
    }
}

impl fmt::Display for VerifyReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = |s: &str| {
            if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            }
        };
        for i in &self.chain_issues {
            writeln!(f, "chain [{}]: {}", h(&i.history), i.issue)?;
        }
        for r in &self.reference_issues {
            match r {
                ReferenceIssue::Missing { history, path } => {
                    writeln!(f, "reference [{}]: {path} is missing", h(history))?
                }
                ReferenceIssue::Modified { history, path, .. } => {
                    writeln!(f, "reference [{}]: {path} was modified", h(history))?
                }
            }
        }
        for p in &self.missing {
            writeln!(f, "missing: {p}")?;
        }
        for p in &self.new_files {
            writeln!(f, "new: {p}")?;
        }
        for m in &self.size_mismatches {
            writeln!(
                f,
                "size mismatch: {} (expected {}, found {})",
                m.path, m.expected, m.actual
            )?;
        }
        for m in &self.hash_mismatches {
            writeln!(
                f,
                "hash mismatch: {} ({} expected {}, found {})",
                m.path, m.format, m.expected, m.actual
            )?;
        }
        for p in &self.unverifiable {
            writeln!(f, "unverifiable (no supported hash format): {p}")?;
        }
        for e in &self.read_errors {
            writeln!(f, "read error: {}: {}", e.path, e.message)?;
        }
        write!(
            f,
            "{} verified, {} problem(s) in {} history(ies)",
            self.verified.len(),
            self.missing.len()
                + self.new_files.len()
                + self.size_mismatches.len()
                + self.hash_mismatches.len()
                + self.unverifiable.len()
                + self.read_errors.len()
                + self.chain_issues.len()
                + self.reference_issues.len(),
            self.histories.len()
        )
    }
}
