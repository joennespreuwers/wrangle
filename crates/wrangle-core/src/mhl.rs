//! ASC MHL in the engine (plan §3.3, §3.8).
//!
//! * **MHL awareness ("hero checksum")**: a card or folder that already
//!   carries `ascmhl/` histories (from the camera, an earlier offload or a
//!   shuttle drive) is checked against **every** hash recorded for each file
//!   in **every** generation, and against the recorded size. Formats the job
//!   does not compute yet are added to the job, so a history that only holds
//!   MD5 is still checked. A mismatch fails that file at the source: the
//!   card no longer holds what was recorded.
//! * **Writing**: once every file on a destination is verified, a new
//!   `transfer` generation is written into each history on it (the copied
//!   ones and the destination root), with nested histories referenced from
//!   their parent. The creator comment records how the hashes were verified:
//!   the spec's in-place source verification would mean writing to the card,
//!   which Wrangle never does.

use crate::engine::Ctx;
use crate::journal::FdState;
use crate::scan::Scan;
use crate::VerifyMode;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use wrangle_hash::{Digest, HashAlgo};
use wrangle_mhl::{
    legacy, mhl_path, now, timestamp_from_system_time, CreatorInfo, HashAction, HashList,
    HashValue, History, MediaHash, ProcessType, RecordedHash, Timestamp, ASCMHL_FOLDER,
};

/// True for anything inside an `ascmhl` folder: history files are copied as
/// files but never hashed into a history or checked against one.
pub(crate) fn in_ascmhl(rel: &Path) -> bool {
    rel.components()
        .any(|c| matches!(c, Component::Normal(n) if n == ASCMHL_FOLDER))
}

/// A copied history's chain file is the one file Wrangle changes after
/// copying it: writing a generation adds an entry. True when `dst` is the
/// chain file `src` with entries added (every entry of `src`, in order, at
/// its start), so it still holds what the card's history recorded.
pub fn chain_grew_from(rel: &Path, src: &Path, dst: &Path) -> bool {
    let is_chain = rel
        .file_name()
        .is_some_and(|n| n == wrangle_mhl::CHAIN_FILE)
        && rel
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == ASCMHL_FOLDER);
    if !is_chain {
        return false;
    }
    let read = |p: &Path| -> Option<Vec<wrangle_mhl::ChainEntry>> {
        if std::fs::symlink_metadata(p).ok()?.len() > wrangle_mhl::MAX_MHL_FILE {
            return None;
        }
        wrangle_mhl::parse_chain(&std::fs::read(p).ok()?).ok()
    };
    match (read(src), read(dst)) {
        (Some(s), Some(d)) => d.len() >= s.len() && d[..s.len()] == s[..],
        _ => false,
    }
}

/// Folders (relative to the source root, `""` for the root) that hold an
/// `ascmhl` history, deepest first.
fn history_roots(scan: &Scan, source: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = scan
        .dirs
        .iter()
        .filter(|d| d.file_name().is_some_and(|n| n == ASCMHL_FOLDER))
        .filter(|d| !in_ascmhl(d.parent().unwrap_or(Path::new(""))))
        .map(|d| d.parent().unwrap_or(Path::new("")).to_path_buf())
        .collect();
    for r in &scan.histories_above {
        if !roots.contains(r) {
            roots.push(r.clone());
        }
    }
    if source.join(ASCMHL_FOLDER).is_dir() && !roots.iter().any(|r| r.as_os_str().is_empty()) {
        roots.push(PathBuf::new());
    }
    roots.sort_by_key(|r| std::cmp::Reverse(r.components().count()));
    roots
}

/// The deepest history root that contains `rel`.
fn owner<'a>(roots: &'a [PathBuf], rel: &Path) -> Option<&'a PathBuf> {
    roots.iter().find(|r| rel.starts_with(r))
}

fn rel_mhl(root: &Path, rel: &Path) -> Option<String> {
    mhl_path(rel.strip_prefix(root).ok()?).ok()
}

/// What the source's own MHL histories say about each file.
#[derive(Default)]
pub(crate) struct SourceHistory {
    /// History folders found, relative to the source (`""` = root).
    pub roots: Vec<PathBuf>,
    /// Recorded hashes per file index (files a history knows about).
    recorded: BTreeMap<usize, Vec<RecordedHash>>,
    /// Files a history lists but the card no longer has.
    pub missing: Vec<String>,
}

impl SourceHistory {
    /// Loads every history on the source. An unreadable or malformed
    /// history is an error: it cannot be checked, so it cannot be trusted.
    pub fn load(source: &Path, scan: &Scan) -> Result<SourceHistory, String> {
        let roots = history_roots(scan, source);
        if roots.is_empty() {
            return Ok(SourceHistory::default());
        }
        let mut histories = Vec::new();
        for r in &roots {
            let h = History::open(source.join(r))
                .map_err(|e| format!("cannot read the MHL history in {}: {e}", show_history(r)))?;
            // A generation that doesn't match its chain was changed after it
            // was written: its hashes can't be trusted to check the card.
            if let Some(issue) = h.chain_issues().first() {
                return Err(format!(
                    "the MHL history in {} is damaged: {issue}",
                    show_history(r)
                ));
            }
            histories.push(h);
        }
        let mut recorded = BTreeMap::new();
        let mut seen: Vec<std::collections::HashSet<String>> =
            vec![Default::default(); roots.len()];
        for (i, f) in scan.files.iter().enumerate() {
            if in_ascmhl(&f.rel) {
                continue;
            }
            let Some(k) = roots.iter().position(|r| f.rel.starts_with(r)) else {
                continue;
            };
            let Some(p) = rel_mhl(&roots[k], &f.rel) else {
                continue;
            };
            let rec = histories[k].recorded_hashes(&p);
            seen[k].insert(p);
            if !rec.is_empty() {
                recorded.insert(i, rec);
            }
        }
        let mut missing = Vec::new();
        for (k, h) in histories.iter().enumerate() {
            for p in h.recorded_paths() {
                if !seen[k].contains(p) {
                    let full = roots[k].join(p);
                    // Only files owned by this history (not a nested one).
                    if owner(&roots, &full) == Some(&roots[k]) {
                        missing.push(show(&full));
                    }
                }
            }
        }
        if scan.partial {
            // A selection leaves files out on purpose.
            missing.clear();
        }
        missing.sort();
        Ok(SourceHistory {
            roots,
            recorded,
            missing,
        })
    }

    /// Algorithms recorded on the card that the job must compute to check
    /// every file.
    pub fn needed_algos(&self) -> Vec<HashAlgo> {
        let mut v: Vec<HashAlgo> = Vec::new();
        for r in self.recorded.values().flatten() {
            if let Ok(a) = HashAlgo::from_str(&r.format) {
                if !v.contains(&a) {
                    v.push(a);
                }
            }
        }
        v
    }

    /// Checks a file's copy-stream hashes and size against every recorded
    /// hash. Returns the problem, if any.
    pub fn check(&self, idx: usize, size: u64, digests: &[&Digest]) -> Option<String> {
        let rec = self.recorded.get(&idx)?;
        for r in rec {
            if let Some(s) = r.size {
                if s != size {
                    return Some(format!(
                        "size {size} does not match the card's MHL history ({s} bytes in {}). \
                         The card no longer holds what was recorded.",
                        r.generation_file
                    ));
                }
            }
            // A `failed` record holds the bad value an earlier check saw.
            if r.action == Some(HashAction::Failed) {
                continue;
            }
            let Some(d) = digests.iter().find(|d| d.algo.name() == r.format) else {
                continue;
            };
            let ours = d.to_mhl_string();
            let same = if r.format == "c4" {
                ours == r.value.trim()
            } else {
                ours.eq_ignore_ascii_case(r.value.trim())
            };
            if !same {
                let which = if r.is_original {
                    "original (hero) hash"
                } else {
                    "hash"
                };
                return Some(format!(
                    "does not match the card's MHL history: {} {which} {} in generation {} ({}), \
                     read now: {ours}. The card no longer holds what was recorded.",
                    r.format, r.value, r.generation, r.generation_file
                ));
            }
        }
        None
    }
}

fn show(p: &Path) -> String {
    if p.as_os_str().is_empty() {
        ".".into()
    } else {
        p.to_string_lossy().replace('\\', "/")
    }
}

/// A history root for messages: `ascmhl` for the card's own history, or
/// `CLIPS/ascmhl` for a nested one.
pub(crate) fn show_history(p: &Path) -> String {
    if p.as_os_str().is_empty() {
        ASCMHL_FOLDER.into()
    } else {
        format!("{}/{ASCMHL_FOLDER}", show(p))
    }
}

fn comment(mode: VerifyMode) -> String {
    match mode {
        VerifyMode::SourceDest => {
            "Wrangle source+dest verification: hashes computed from the copy \
             stream; every destination file re-read uncached and matched; the source re-read \
             independently (uncached) and matched. The source was not written to."
                .into()
        }
        VerifyMode::Dest => "Wrangle dest verification: hashes computed from the copy stream; \
             every destination file re-read uncached and matched. The source was not re-read."
            .into(),
        VerifyMode::Inline => {
            "Wrangle inline: hashes from the copy stream only, not read back.".into()
        }
    }
}

fn media_hash(
    path: String,
    size: u64,
    mtime: std::time::SystemTime,
    digests: &[&Digest],
    history: &History,
    hash_date: Timestamp,
) -> Result<MediaHash, String> {
    let hashes = digests
        .iter()
        .filter(|d| d.algo.in_ascmhl())
        .map(|d| {
            let v = d.to_mhl_string();
            let action = history.classify(&path, d.algo.name(), &v);
            HashValue::new(d.algo.name(), v)
                .with_action(action)
                .with_hash_date(hash_date)
        })
        .collect();
    MediaHash::file(&path, size, Some(mtime), hashes).map_err(|e| e.to_string())
}

/// Writes the MHL files for destination `d`. Every file must be verified
/// there. Returns the written files relative to the destination root.
pub(crate) fn write_destination(ctx: &Ctx, d: usize) -> Result<Vec<String>, String> {
    let data = &ctx.data;
    let dest_root = &data.dests[d].root;
    let version = env!("CARGO_PKG_VERSION");
    let hash_date = now();
    let folder = dest_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Every history on the destination: the copied ones plus the root.
    let mut roots = ctx.source_history.roots.clone();
    if !roots.iter().any(|r| r.as_os_str().is_empty()) {
        roots.push(PathBuf::new());
    }
    roots.sort_by_key(|r| std::cmp::Reverse(r.components().count()));

    let mut ignore: Vec<String> = data.job.ignore.clone();
    if data.job.options.legacy_mhl {
        ignore.push(legacy::ignore_pattern(&folder));
    }

    let mut written = Vec::new();
    let mut opened: Vec<(PathBuf, History)> = Vec::new();
    for r in &roots {
        let abs = dest_root.join(r);
        let mut history = History::open(&abs).map_err(|e| e.to_string())?;
        // A previous run may have stopped between writing a generation and
        // chaining it.
        history
            .complete_interrupted_write()
            .map_err(|e| format!("{}: {e}", show(r)))?;
        let mut header = HashList::new(
            CreatorInfo::wrangle(version).with_comment(comment(data.job.mode)),
            ProcessType::Transfer,
        );
        if r.as_os_str().is_empty() {
            header.add_ignore_patterns(ignore.iter().cloned());
        } else {
            header.add_ignore_patterns(data.job.ignore.iter().cloned());
        }
        let mut gw = history
            .start_generation(header)
            .map_err(|e| format!("{}: {e}", show(r)))?;
        for f in &data.files {
            if in_ascmhl(&f.rel) || owner(&roots, &f.rel) != Some(r) {
                continue;
            }
            if f.dests[d].state != FdState::Verified {
                return Err(format!("{} is not verified", show(&f.rel)));
            }
            let Some(primary) = &f.source_hash else {
                return Err(format!("{} has no hash", show(&f.rel)));
            };
            let mut digests = vec![primary];
            digests.extend(f.other_hashes.iter());
            let p = rel_mhl(r, &f.rel).ok_or_else(|| format!("bad path {}", show(&f.rel)))?;
            let m = media_hash(p, f.size, f.mtime, &digests, &history, hash_date)?;
            gw.add(m).map_err(|e| e.to_string())?;
        }
        // Nested histories directly below this one.
        for (child_rel, child) in &opened {
            if child_rel != r
                && owner(&roots, child_rel.parent().unwrap_or(Path::new(""))) == Some(r)
            {
                if let Some(reference) = child.reference_from(&abs).map_err(|e| e.to_string())? {
                    gw.add_reference(reference);
                }
            }
        }
        let path = gw.finish(&mut history).map_err(|e| e.to_string())?;
        written.push(show(path.strip_prefix(dest_root).unwrap_or(&path)));
        opened.push((r.clone(), history));
    }

    if data.job.options.legacy_mhl {
        let start = timestamp_from_system_time(data.job.created);
        let creator = legacy::LegacyCreatorInfo::wrangle(version, start, now());
        let mut entries = Vec::new();
        for f in &data.files {
            if in_ascmhl(&f.rel) {
                continue;
            }
            let primary = f.source_hash.as_ref().expect("checked above");
            let mut digests = vec![primary];
            digests.extend(f.other_hashes.iter());
            let hashes: Vec<HashValue> = digests
                .iter()
                .filter(|d| legacy::legacy_tag(d.algo.name()).is_some())
                .map(|d| HashValue::new(d.algo.name(), d.to_mhl_string()).with_hash_date(hash_date))
                .collect();
            let p = mhl_path(&f.rel).map_err(|e| e.to_string())?;
            entries.push(
                MediaHash::file(&p, f.size, Some(f.mtime), hashes).map_err(|e| e.to_string())?,
            );
        }
        let path = legacy::write_legacy_file(dest_root, &creator, &entries)
            .map_err(|e| format!("MHL 1.1: {e}"))?;
        written.push(show(path.strip_prefix(dest_root).unwrap_or(&path)));
    }
    Ok(written)
}
