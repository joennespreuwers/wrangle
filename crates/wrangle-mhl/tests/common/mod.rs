#![allow(dead_code)]

use md5::{Digest, Md5};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use xxhash_rust::xxh64::xxh64;

/// Test hash function: xxh64 and md5 as lowercase hex.
pub fn hasher(path: &Path, format: &str) -> io::Result<Option<String>> {
    let data = fs::read(path)?;
    Ok(match format {
        "xxh64" => Some(format!("{:016x}", xxh64(&data, 0))),
        "md5" => Some(format!("{:x}", Md5::digest(&data))),
        _ => None,
    })
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            fs::copy(e.path(), target).unwrap();
        }
    }
}

pub fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = wrangle_mhl::local_path(root, rel).unwrap();
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Hashes every non-ignored file under `root` (skipping nested histories,
/// which are referenced instead) and writes a new generation, like
/// `ascmhl create` without directory hashes.
pub fn seal(
    root: &Path,
    formats: &[&str],
    process: wrangle_mhl::ProcessType,
    extra_ignore: &[String],
) -> wrangle_mhl::Result<PathBuf> {
    use wrangle_mhl::{CreatorInfo, HashList, HashValue, History, IgnoreSpec, MediaHash};

    let mut history = History::open(root)?;
    let mut list = HashList::new(CreatorInfo::wrangle(env!("CARGO_PKG_VERSION")), process);
    list.ignore_patterns = history.latest_ignore_patterns();
    list.add_ignore_patterns(extra_ignore.iter().cloned());
    let ignore = IgnoreSpec::new(list.ignore_patterns.clone())?;

    let mut files = Vec::new();
    let mut children = Vec::new();
    collect(history.root(), "", &ignore, &mut files, &mut children);

    for rel in files {
        let path = wrangle_mhl::local_path(history.root(), &rel).unwrap();
        let md = fs::metadata(&path).unwrap();
        let mut hashes = Vec::new();
        for f in formats {
            let value = hasher(&path, f).unwrap().expect("supported format");
            let action = history.classify(&rel, f, &value);
            hashes.push(
                HashValue::new(*f, value)
                    .with_action(action)
                    .with_hash_date(wrangle_mhl::now()),
            );
        }
        // Build from a native path to exercise separator conversion.
        let native = wrangle_mhl::local_path(Path::new(""), &rel).unwrap();
        list.hashes.push(MediaHash::file(
            &native,
            md.len(),
            md.modified().ok(),
            hashes,
        )?);
    }
    for child in children {
        let child_root = wrangle_mhl::local_path(history.root(), &child).unwrap();
        let child_history = History::open(&child_root)?;
        if let Some(r) = child_history.reference_from(history.root())? {
            list.references.push(r);
        }
    }
    history.write_generation(list)
}

fn collect(
    dir: &Path,
    rel_dir: &str,
    ignore: &wrangle_mhl::IgnoreSpec,
    files: &mut Vec<String>,
    children: &mut Vec<String>,
) {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    for name in names {
        let rel = format!("{rel_dir}{name}");
        let path = dir.join(&name);
        let is_dir = path.is_dir();
        if (rel_dir.is_empty() && name == wrangle_mhl::ASCMHL_FOLDER)
            || ignore.is_ignored(&rel, is_dir)
        {
            continue;
        }
        if is_dir {
            if path.join(wrangle_mhl::ASCMHL_FOLDER).is_dir() {
                children.push(rel);
            } else {
                collect(&path, &format!("{rel}/"), ignore, files, children);
            }
        } else {
            files.push(rel);
        }
    }
}
