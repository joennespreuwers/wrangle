//! Can every source name be stored, unchanged, on a destination? (plan §5.1)
//!
//! Camera files are never silently renamed. Preflight therefore refuses a
//! job before writing a byte when a destination would reject, alter or merge
//! a name. This module holds the pure rules; it does no I/O.
//!
//! - [`check_name`] checks one path component against a [`FsFamily`].
//! - [`check_paths`] checks a whole tree of relative paths, including the
//!   full destination path length for the [`Host`] doing the writing.
//! - [`file_too_large`] checks a file size (FAT32 stops at 4 GiB − 1).
//! - [`find_collisions`] finds names that differ on the source but become the
//!   same name on the destination (letter case, Unicode NFC/NFD).
//! - [`describe_name_issues`] and [`describe_collisions`] turn the results
//!   into a message that lists every offending relative path.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::{is_nfc, is_nfd, UnicodeNormalization};

/// The kind of file system a destination uses, as far as naming rules go.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FsFamily {
    Ntfs,
    Fat32,
    ExFat,
    Apfs,
    HfsPlus,
    Ext4,
    /// A network share. The server's real file system is unknown, and
    /// Windows clients apply Windows rules, so Windows rules apply.
    Smb,
    /// Detection failed. Every rule of every family applies (the strictest
    /// union), except [`file_too_large`]; see there.
    Unknown,
}

impl FsFamily {
    /// Every family, for tests and tables.
    pub const ALL: [FsFamily; 8] = [
        FsFamily::Ntfs,
        FsFamily::Fat32,
        FsFamily::ExFat,
        FsFamily::Apfs,
        FsFamily::HfsPlus,
        FsFamily::Ext4,
        FsFamily::Smb,
        FsFamily::Unknown,
    ];

    /// Windows naming rules: `<>:"/\|?*`, control characters, trailing dot
    /// or space, and reserved device names.
    fn windows_rules(self) -> bool {
        matches!(
            self,
            FsFamily::Ntfs | FsFamily::Fat32 | FsFamily::ExFat | FsFamily::Smb | FsFamily::Unknown
        )
    }

    /// On HFS+ and APFS, `:` is stored but Finder shows it as `/` (HFS+ uses
    /// `:` as its on-disk separator), so the name does not survive a round
    /// trip through Finder or other Mac tools.
    fn finder_colon(self) -> bool {
        matches!(self, FsFamily::Apfs | FsFamily::HfsPlus | FsFamily::Unknown)
    }

    /// Every family except ext4 stores names as Unicode (UTF-8 on APFS,
    /// UTF-16 elsewhere), so a name that is not valid Unicode cannot be
    /// stored as-is.
    fn needs_unicode(self) -> bool {
        !matches!(self, FsFamily::Ext4)
    }

    /// Whether a volume of this family is case-insensitive by default.
    ///
    /// APFS and HFS+ can be formatted case-sensitive and ext4 can have
    /// case-folding folders, so callers should probe the real volume when
    /// they can and use this only as a fallback.
    pub fn usually_case_insensitive(self) -> bool {
        !matches!(self, FsFamily::Ext4)
    }

    /// The name-length limits of this family, all of which must hold.
    fn name_limits(self) -> &'static [(usize, LengthUnit)] {
        use LengthUnit::*;
        match self {
            FsFamily::Ntfs | FsFamily::Fat32 | FsFamily::ExFat | FsFamily::Smb => {
                &[(255, Utf16Units)]
            }
            // HFS+ stores names decomposed (NFD), so the limit applies to
            // the decomposed form.
            FsFamily::HfsPlus => &[(255, Utf16UnitsNfd)],
            // APFS takes 255 UTF-16 units (measured: 255 CJK characters,
            // 765 bytes, are accepted); ext4 takes 255 bytes.
            FsFamily::Apfs => &[(255, Utf16Units)],
            FsFamily::Ext4 => &[(255, Bytes)],
            FsFamily::Unknown => &[(255, Bytes), (255, Utf16Units), (255, Utf16UnitsNfd)],
        }
    }
}

impl fmt::Display for FsFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FsFamily::Ntfs => "NTFS",
            FsFamily::Fat32 => "FAT32",
            FsFamily::ExFat => "exFAT",
            FsFamily::Apfs => "APFS",
            FsFamily::HfsPlus => "HFS+",
            FsFamily::Ext4 => "ext4",
            FsFamily::Smb => "SMB share",
            FsFamily::Unknown => "unknown file system",
        })
    }
}

/// How a length is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LengthUnit {
    /// Bytes as stored (UTF-8 for valid Unicode).
    Bytes,
    /// UTF-16 code units (what NTFS, FAT and exFAT count).
    Utf16Units,
    /// UTF-16 code units of the decomposed (NFD) form (what HFS+ counts).
    Utf16UnitsNfd,
}

impl LengthUnit {
    fn measure(self, s: &OsStr) -> usize {
        match self {
            LengthUnit::Bytes => s.as_encoded_bytes().len(),
            // Lossy conversion maps each invalid sequence to one U+FFFD,
            // which is one UTF-16 unit, as an unpaired surrogate is on
            // Windows.
            LengthUnit::Utf16Units => s.to_string_lossy().encode_utf16().count(),
            LengthUnit::Utf16UnitsNfd => s.to_string_lossy().nfd().map(char::len_utf16).sum(),
        }
    }
}

impl fmt::Display for LengthUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LengthUnit::Bytes => "bytes",
            LengthUnit::Utf16Units => "UTF-16 units",
            LengthUnit::Utf16UnitsNfd => "UTF-16 units (decomposed)",
        })
    }
}

/// The OS doing the writing, which sets the whole-path length limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Host {
    /// `long_paths`: whether paths are passed with the `\\?\` prefix (or
    /// the process is long-path aware). Without it Win32 stops at
    /// `MAX_PATH` = 260 UTF-16 units including the terminating NUL.
    Windows { long_paths: bool },
    /// `PATH_MAX` = 1024 bytes including the terminating NUL.
    MacOs,
    /// Linux and other Unix: `PATH_MAX` = 4096 bytes including the NUL.
    Linux,
}

impl Host {
    /// The host this binary is built for.
    pub fn current(windows_long_paths: bool) -> Host {
        if cfg!(windows) {
            Host::Windows {
                long_paths: windows_long_paths,
            }
        } else if cfg!(target_os = "macos") {
            Host::MacOs
        } else {
            Host::Linux
        }
    }

    /// Longest full path, without the terminating NUL.
    pub fn max_path(self) -> (usize, LengthUnit) {
        match self {
            Host::Windows { long_paths: false } => (259, LengthUnit::Utf16Units),
            // 32,767 minus the `\\?\` prefix and the NUL.
            Host::Windows { long_paths: true } => (32_762, LengthUnit::Utf16Units),
            Host::MacOs => (1023, LengthUnit::Bytes),
            Host::Linux => (4095, LengthUnit::Bytes),
        }
    }
}

/// Why a name or path cannot be stored faithfully.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NameProblem {
    /// Empty, `.`, `..`, or a root/drive prefix where a name was expected.
    NotAName,
    /// A character the file system does not allow (`<>:"/\|?*`, or `/`).
    IllegalChar(char),
    /// A control character (U+0000–U+001F; only NUL on ext4/APFS/HFS+).
    ControlChar(u32),
    /// `:` on HFS+/APFS, which Finder shows as `/`.
    ColonOnMac,
    /// Windows strips a trailing dot or space, so the name would change.
    TrailingDotOrSpace,
    /// A Windows device name (`CON`, `NUL`, `COM1`, …), with any extension.
    /// Holds the device name, upper-cased.
    ReservedName(String),
    /// Not valid Unicode, but the file system stores Unicode names.
    NotUnicode,
    /// One component is longer than the file system allows.
    NameTooLong {
        len: usize,
        max: usize,
        unit: LengthUnit,
    },
    /// The whole destination path is longer than the host allows.
    PathTooLong {
        len: usize,
        max: usize,
        unit: LengthUnit,
    },
}

impl NameProblem {
    /// Groups problems of the same kind in reports, in a fixed order.
    fn rank(&self) -> u8 {
        match self {
            NameProblem::NotAName => 0,
            NameProblem::NotUnicode => 1,
            NameProblem::IllegalChar(_) => 2,
            NameProblem::ControlChar(_) => 3,
            NameProblem::ColonOnMac => 4,
            NameProblem::TrailingDotOrSpace => 5,
            NameProblem::ReservedName(_) => 6,
            NameProblem::NameTooLong { .. } => 7,
            NameProblem::PathTooLong { .. } => 8,
        }
    }

    /// One-line heading for a group of paths with this kind of problem.
    fn heading(&self, fs: FsFamily) -> String {
        match self {
            NameProblem::NotAName => "not a usable file or folder name".into(),
            NameProblem::NotUnicode => {
                format!("name is not valid Unicode; {fs} can only store Unicode names")
            }
            NameProblem::IllegalChar(_) => {
                format!("name contains a character {fs} does not allow")
            }
            NameProblem::ControlChar(_) => {
                format!("name contains a control character {fs} does not allow")
            }
            NameProblem::ColonOnMac => "name contains ':', which macOS Finder shows as '/'".into(),
            NameProblem::TrailingDotOrSpace => {
                "name ends in a dot or space, which Windows silently strips".into()
            }
            NameProblem::ReservedName(_) => {
                "name is a reserved Windows device name (CON, PRN, AUX, NUL, COM1-9, LPT1-9), \
                 with or without an extension"
                    .into()
            }
            NameProblem::NameTooLong { .. } => format!("name is longer than {fs} allows"),
            NameProblem::PathTooLong { .. } => {
                "full destination path is longer than this computer allows".into()
            }
        }
    }
}

impl fmt::Display for NameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameProblem::NotAName => f.write_str("not a file or folder name"),
            NameProblem::IllegalChar(c) => write!(f, "contains '{c}'"),
            NameProblem::ControlChar(c) => write!(f, "contains control character U+{c:04X}"),
            NameProblem::ColonOnMac => f.write_str("contains ':' (shown as '/' in Finder)"),
            NameProblem::TrailingDotOrSpace => f.write_str("ends in a dot or space"),
            NameProblem::ReservedName(n) => write!(f, "is the reserved device name {n}"),
            NameProblem::NotUnicode => f.write_str("is not valid Unicode"),
            NameProblem::NameTooLong { len, max, unit } => {
                write!(f, "name is {len} {unit}, limit {max}")
            }
            NameProblem::PathTooLong { len, max, unit } => {
                write!(f, "path is {len} {unit}, limit {max}")
            }
        }
    }
}

/// Characters Windows (and FAT/exFAT/NTFS through Win32) never allows.
pub const WINDOWS_ILLEGAL: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Device names Windows reserves, in any case, with or without extension.
/// Includes the superscript-digit forms (`COM¹`) Windows also reserves.
const RESERVED: [&str; 30] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5",
    "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Checks one path component (a file or folder name, not a path).
///
/// Returns the first problem found. A name that passes is stored byte for
/// byte, except that HFS+ stores names decomposed (NFD); that change is
/// harmless on its own and [`find_collisions`] catches the case where it
/// merges two names.
pub fn check_name(component: &OsStr, fs: FsFamily) -> Result<(), NameProblem> {
    let bytes = component.as_encoded_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." {
        return Err(NameProblem::NotAName);
    }

    let Some(name) = component.to_str() else {
        if fs.needs_unicode() {
            return Err(NameProblem::NotUnicode);
        }
        // ext4: any bytes except '/' and NUL.
        if bytes.contains(&0) {
            return Err(NameProblem::ControlChar(0));
        }
        if bytes.contains(&b'/') {
            return Err(NameProblem::IllegalChar('/'));
        }
        return check_length(component, fs);
    };

    for ch in name.chars() {
        let code = ch as u32;
        if code == 0 || (fs.windows_rules() && code < 0x20) {
            return Err(NameProblem::ControlChar(code));
        }
        if ch == '/' || (fs.windows_rules() && WINDOWS_ILLEGAL.contains(&ch)) {
            return Err(NameProblem::IllegalChar(ch));
        }
        if ch == ':' && fs.finder_colon() {
            return Err(NameProblem::ColonOnMac);
        }
    }

    if fs.windows_rules() {
        if name.ends_with('.') || name.ends_with(' ') {
            return Err(NameProblem::TrailingDotOrSpace);
        }
        if let Some(device) = reserved_device(name) {
            return Err(NameProblem::ReservedName(device.to_string()));
        }
    }

    check_length(component, fs)
}

/// The reserved device name `name` maps to on Windows, if any. Windows
/// looks at the part before the first dot, ignoring trailing spaces, so
/// `con.txt`, `Nul .mov` and `COM1.tar.gz` are all devices.
fn reserved_device(name: &str) -> Option<&'static str> {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    RESERVED.iter().copied().find(|r| *r == upper)
}

fn check_length(component: &OsStr, fs: FsFamily) -> Result<(), NameProblem> {
    for &(max, unit) in fs.name_limits() {
        let len = unit.measure(component);
        if len > max {
            return Err(NameProblem::NameTooLong { len, max, unit });
        }
    }
    Ok(())
}

/// Whether a file of `size` bytes is too large for the file system.
///
/// Only FAT32 has a limit that camera media hits: 4 GiB − 1 bytes. For
/// [`FsFamily::Unknown`] this returns `false`: a too-large write fails
/// loudly (`EFBIG`) and is reported per file, whereas refusing every big
/// file on an undetected volume would block real work.
pub fn file_too_large(size: u64, fs: FsFamily) -> bool {
    match fs {
        FsFamily::Fat32 => size > FAT32_MAX_FILE,
        _ => false,
    }
}

/// Largest file FAT32 can hold: 4 GiB − 1 bytes.
pub const FAT32_MAX_FILE: u64 = (4 << 30) - 1;

/// One name that cannot be stored, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameIssue {
    /// Relative to the source root. For a bad folder name, the folder.
    pub path: PathBuf,
    pub problem: NameProblem,
}

impl fmt::Display for NameIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", shown(&self.path), self.problem)
    }
}

/// Checks every name in a tree, and every full destination path.
///
/// `rel_paths` are file paths relative to the source root; their folders
/// are checked too. A bad folder name is reported once, at the folder, and
/// nothing below it is checked further. `dest_root` is where the tree will
/// land (`<dest>/<source name>`); it only counts toward the path length.
pub fn check_paths(
    dest_root: &Path,
    rel_paths: &[PathBuf],
    fs: FsFamily,
    host: Host,
) -> Vec<NameIssue> {
    let mut issues = Vec::new();
    let mut prefixes = BTreeSet::new();
    let mut files = BTreeSet::new();
    for p in rel_paths {
        if p.components().any(|c| !matches!(c, Component::Normal(_))) {
            issues.push(NameIssue {
                path: p.clone(),
                problem: NameProblem::NotAName,
            });
            continue;
        }
        files.insert(p.as_path());
        for prefix in p.ancestors() {
            if !prefix.as_os_str().is_empty() {
                prefixes.insert(prefix);
            }
        }
    }

    // Path's ordering is by component, so a folder sorts before its
    // contents and a bad folder is found before anything under it.
    let mut bad: Vec<&Path> = Vec::new();
    for prefix in prefixes {
        if bad.iter().any(|b| prefix.starts_with(b)) {
            continue;
        }
        let name = prefix.file_name().unwrap_or_default();
        if let Err(problem) = check_name(name, fs) {
            bad.push(prefix);
            issues.push(NameIssue {
                path: prefix.to_path_buf(),
                problem,
            });
        }
    }

    let (max, unit) = host.max_path();
    for file in files {
        if bad.iter().any(|b| file.starts_with(b)) {
            continue;
        }
        // The copy is first written under a temp name of fixed length in
        // the same folder: that path must fit too.
        let name = unit.measure(file.file_name().unwrap_or_default());
        let len = unit.measure(dest_root.join(file).as_os_str()) - name
            + name.max(crate::copy::temp_len(name));
        if len > max {
            issues.push(NameIssue {
                path: file.to_path_buf(),
                problem: NameProblem::PathTooLong { len, max, unit },
            });
        }
    }
    issues
}

/// A refusal message for name issues on one destination, grouped by kind
/// of problem, listing every offending relative path. Empty if no issues.
pub fn describe_name_issues(issues: &[NameIssue], fs: FsFamily) -> String {
    if issues.is_empty() {
        return String::new();
    }
    let mut groups: BTreeMap<u8, Vec<&NameIssue>> = BTreeMap::new();
    for i in issues {
        groups.entry(i.problem.rank()).or_default().push(i);
    }
    let mut out = format!(
        "{} name(s) cannot be stored unchanged on this {fs} destination. \
         Wrangle never renames camera files; rename them on a copy of the \
         source or choose another destination.\n",
        issues.len()
    );
    for group in groups.values() {
        out.push_str(&format!("\n{}:\n", group[0].problem.heading(fs)));
        for i in group {
            out.push_str(&format!("  {}  ({})\n", shown(&i.path), i.problem));
        }
    }
    out
}

/// How two names that differ on the source become the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CollisionKind {
    /// They differ only in letter case (`clip.MOV` / `Clip.mov`).
    Case,
    /// They differ only in Unicode normalization: one composed (NFC), one
    /// decomposed (NFD). They look identical.
    Unicode,
    /// Both.
    CaseAndUnicode,
}

/// One entry in a [`Collision`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CollisionEntry {
    /// Relative to the source root, original bytes.
    pub path: PathBuf,
    /// A folder (its contents would merge) rather than a file.
    pub is_dir: bool,
}

/// Source paths in the same folder that become one path on the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collision {
    pub kind: CollisionKind,
    /// Two or more, sorted by their bytes.
    pub entries: Vec<CollisionEntry>,
}

impl fmt::Display for Collision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let any_dir = self.entries.iter().any(|e| e.is_dir);
        let what = match self.kind {
            CollisionKind::Case => "differ only in letter case",
            CollisionKind::Unicode => {
                "differ only in Unicode form (composed vs decomposed accents) and look identical"
            }
            CollisionKind::CaseAndUnicode => "differ only in letter case and Unicode form",
        };
        write!(f, "these names {what}")?;
        if any_dir {
            f.write_str("; the folders would be merged")?;
        }
        f.write_str(":")?;
        for e in &self.entries {
            write!(
                f,
                "\n  {}{}",
                shown(&e.path),
                if e.is_dir { "/" } else { "" }
            )?;
            if self.kind != CollisionKind::Case {
                let name = e.path.file_name().unwrap_or_default().to_string_lossy();
                write!(f, "  {:?} {}", name, nf_label(&name))?;
            }
        }
        Ok(())
    }
}

/// A refusal message for collisions, listing every colliding relative path.
/// Empty if there are none.
pub fn describe_collisions(collisions: &[Collision]) -> String {
    if collisions.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "{} group(s) of names would become the same name on the destination, \
         so one would overwrite or merge into another. Wrangle never renames \
         camera files; rename them on a copy of the source.\n",
        collisions.len()
    );
    for c in collisions {
        out.push_str(&format!("\n{c}\n"));
    }
    out
}

/// Finds paths that are different on the source but the same on a
/// destination.
///
/// `paths` are file paths relative to the source root; their folders are
/// considered too, so `A/x.mov` and `a/y.mov` collide at the folders `A`
/// and `a` (the trees would merge). Names are compared after Unicode NFC
/// normalization always (APFS and HFS+ treat NFC and NFD as one name), and
/// after case folding when `case_insensitive`. Each collision is reported
/// at the shallowest level where it happens; entries keep their original
/// bytes. The result does not depend on the order of `paths`.
pub fn find_collisions(paths: &[PathBuf], case_insensitive: bool) -> Vec<Collision> {
    let mut all: BTreeSet<&Path> = BTreeSet::new();
    let mut files: BTreeSet<&Path> = BTreeSet::new();
    for p in paths {
        files.insert(p.as_path());
        for prefix in p.ancestors() {
            if !prefix.as_os_str().is_empty() {
                all.insert(prefix);
            }
        }
    }

    let mut groups: BTreeMap<Vec<Key>, BTreeSet<&Path>> = BTreeMap::new();
    for p in &all {
        let key = p
            .components()
            .map(|c| Key::new(c.as_os_str(), case_insensitive))
            .collect();
        groups.entry(key).or_default().insert(p);
    }

    let mut out = Vec::new();
    for members in groups.into_values() {
        // Members that differ only above their last component collide
        // because their parents do; that collision is reported there.
        let names: BTreeSet<&[u8]> = members
            .iter()
            .map(|p| p.file_name().unwrap_or_default().as_encoded_bytes())
            .collect();
        if names.len() < 2 {
            continue;
        }
        let mut entries: Vec<CollisionEntry> = members
            .iter()
            .map(|p| CollisionEntry {
                path: p.to_path_buf(),
                // Only files were given, so any other prefix is a folder.
                is_dir: !files.contains(p),
            })
            .collect();
        entries.sort_by(|a, b| {
            a.path
                .as_os_str()
                .as_encoded_bytes()
                .cmp(b.path.as_os_str().as_encoded_bytes())
        });
        let kind = collision_kind(members.iter().map(|p| p.file_name().unwrap_or_default()));
        out.push(Collision { kind, entries });
    }
    out.sort_by(|a, b| {
        let first = |c: &Collision| c.entries[0].path.as_os_str().as_encoded_bytes().to_vec();
        first(a).cmp(&first(b))
    });
    out
}

/// Comparison key for one component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Text(String),
    /// Not valid Unicode: compared by bytes (ASCII case folded if asked).
    Bytes(Vec<u8>),
}

impl Key {
    fn new(c: &OsStr, case_insensitive: bool) -> Key {
        match c.to_str() {
            Some(s) if case_insensitive => Key::Text(fold(s)),
            Some(s) => Key::Text(s.nfc().collect()),
            None if case_insensitive => Key::Bytes(c.as_encoded_bytes().to_ascii_lowercase()),
            None => Key::Bytes(c.as_encoded_bytes().to_vec()),
        }
    }
}

/// Full Unicode case folding of the decomposed form, recomposed: equal for
/// names that differ only in case and/or normalization. Full folding, not
/// `to_lowercase`: APFS treats `Straße`/`Strasse`, `ﬁ`/`fi` and `ς`/`σ` as
/// one name, and a missed pair merges two folders on the destination.
fn fold(s: &str) -> String {
    let d: String = s.nfd().collect();
    caseless::default_case_fold_str(&d).nfc().collect()
}

fn collision_kind<'a>(names: impl Iterator<Item = &'a OsStr>) -> CollisionKind {
    let names: Vec<String> = names.map(|n| n.to_string_lossy().into_owned()).collect();
    let all_eq = |f: &dyn Fn(&str) -> String| names.windows(2).all(|w| f(&w[0]) == f(&w[1]));
    if all_eq(&|s| s.nfc().collect()) {
        CollisionKind::Unicode
    } else if all_eq(&|s| caseless::default_case_fold_str(s)) {
        CollisionKind::Case
    } else {
        CollisionKind::CaseAndUnicode
    }
}

fn nf_label(s: &str) -> &'static str {
    match (is_nfc(s), is_nfd(s)) {
        (true, true) => "(no accents)",
        (true, false) => "(composed, NFC)",
        (false, true) => "(decomposed, NFD)",
        (false, false) => "(mixed)",
    }
}

/// A path for messages: lossy UTF-8 with control characters escaped.
pub(crate) fn shown(p: &Path) -> String {
    let mut out = String::new();
    for ch in p.to_string_lossy().chars() {
        if ch.is_control() {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ok(name: &str, fs: FsFamily) -> bool {
        check_name(OsStr::new(name), fs).is_ok()
    }

    fn err(name: &str, fs: FsFamily) -> NameProblem {
        check_name(OsStr::new(name), fs).expect_err(name)
    }

    fn pb(v: &[&str]) -> Vec<PathBuf> {
        v.iter().map(PathBuf::from).collect()
    }

    const WIN: [FsFamily; 5] = [
        FsFamily::Ntfs,
        FsFamily::Fat32,
        FsFamily::ExFat,
        FsFamily::Smb,
        FsFamily::Unknown,
    ];
    const POSIXISH: [FsFamily; 3] = [FsFamily::Apfs, FsFamily::HfsPlus, FsFamily::Ext4];

    #[test]
    fn plain_camera_names_pass_everywhere() {
        for fs in FsFamily::ALL {
            for n in [
                "A001C003_230101_R1AB.MXF",
                "clip.mov",
                "IMG_0001.JPG",
                ".hidden",
                "Ünïcödé",
            ] {
                assert!(ok(n, fs), "{n} on {fs}");
            }
        }
    }

    #[test]
    fn not_a_name() {
        for fs in FsFamily::ALL {
            for n in ["", ".", ".."] {
                assert_eq!(err(n, fs), NameProblem::NotAName);
            }
        }
    }

    #[test]
    fn windows_illegal_chars() {
        for fs in WIN {
            for c in WINDOWS_ILLEGAL {
                let n = format!("a{c}b");
                assert_eq!(err(&n, fs), NameProblem::IllegalChar(c), "{n} on {fs}");
            }
        }
        for fs in POSIXISH {
            for c in ['<', '>', '"', '\\', '|', '?', '*'] {
                assert!(ok(&format!("a{c}b"), fs), "{c} on {fs}");
            }
            assert_eq!(err("a/b", fs), NameProblem::IllegalChar('/'));
        }
    }

    #[test]
    fn control_chars() {
        for fs in WIN {
            for code in [1u32, 0x09, 0x0a, 0x1f] {
                let n = format!("a{}b", char::from_u32(code).unwrap());
                assert_eq!(err(&n, fs), NameProblem::ControlChar(code));
            }
            assert!(ok("a\u{7f}b", fs), "DEL is allowed on {fs}");
        }
        for fs in POSIXISH {
            assert!(ok("a\nb", fs));
            assert_eq!(err("a\0b", fs), NameProblem::ControlChar(0));
        }
    }

    #[test]
    fn colon_on_mac_and_windows() {
        assert_eq!(err("a:b", FsFamily::Apfs), NameProblem::ColonOnMac);
        assert_eq!(err("a:b", FsFamily::HfsPlus), NameProblem::ColonOnMac);
        assert_eq!(err("a:b", FsFamily::Fat32), NameProblem::IllegalChar(':'));
        assert_eq!(err("a:b", FsFamily::ExFat), NameProblem::IllegalChar(':'));
        assert!(ok("a:b", FsFamily::Ext4));
    }

    #[test]
    fn trailing_dot_or_space() {
        for fs in WIN {
            assert_eq!(err("clip.", fs), NameProblem::TrailingDotOrSpace);
            assert_eq!(err("clip ", fs), NameProblem::TrailingDotOrSpace);
            assert!(ok(" clip", fs));
            assert!(ok(".clip", fs));
        }
        for fs in POSIXISH {
            assert!(ok("clip.", fs));
            assert!(ok("clip ", fs));
        }
    }

    #[test]
    fn reserved_names() {
        for fs in WIN {
            for n in [
                "CON",
                "con",
                "Con.txt",
                "nul.tar.gz",
                "Aux.MOV",
                "prn",
                "COM1",
                "com9.x",
                "LPT1",
                "lpt9.mxf",
                "NUL .mov",
                "COM¹",
                "conin$",
            ] {
                assert!(
                    matches!(err(n, fs), NameProblem::ReservedName(_)),
                    "{n} on {fs}"
                );
            }
            for n in [
                "CONSOLE", "COM0", "COM10", "LPT", "xCON", "NULL.txt", "AUX_1",
            ] {
                assert!(ok(n, fs), "{n} on {fs}");
            }
        }
        assert_eq!(
            err("con.mov", FsFamily::Ntfs),
            NameProblem::ReservedName("CON".into())
        );
        for fs in POSIXISH {
            assert!(ok("CON", fs));
            assert!(ok("nul.mov", fs));
        }
    }

    #[test]
    fn component_length() {
        let a255 = "a".repeat(255);
        let a256 = "a".repeat(256);
        for fs in FsFamily::ALL {
            assert!(ok(&a255, fs), "{fs}");
            assert!(matches!(
                err(&a256, fs),
                NameProblem::NameTooLong {
                    len: 256,
                    max: 255,
                    ..
                }
            ));
        }
        // 200 × 'é' (NFC): 400 bytes, 200 UTF-16 units, 400 units decomposed.
        let e200 = "é".repeat(200);
        assert!(ok(&e200, FsFamily::Ntfs));
        assert!(ok(&e200, FsFamily::ExFat));
        // APFS counts UTF-16 units, like exFAT.
        assert!(ok(&e200, FsFamily::Apfs));
        assert!(matches!(
            err(&e200, FsFamily::Ext4),
            NameProblem::NameTooLong {
                len: 400,
                unit: LengthUnit::Bytes,
                ..
            }
        ));
        assert!(matches!(
            err(&e200, FsFamily::HfsPlus),
            NameProblem::NameTooLong {
                len: 400,
                unit: LengthUnit::Utf16UnitsNfd,
                ..
            }
        ));
        assert!(!ok(&e200, FsFamily::Unknown));
        // Astral characters are 2 UTF-16 units each.
        let emoji128 = "🎬".repeat(128);
        assert!(matches!(
            err(&emoji128, FsFamily::Ntfs),
            NameProblem::NameTooLong {
                len: 256,
                unit: LengthUnit::Utf16Units,
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_names() {
        use std::os::unix::ffi::OsStrExt;
        let n = OsStr::from_bytes(b"clip\xff.mov");
        for fs in FsFamily::ALL {
            if fs == FsFamily::Ext4 {
                assert!(check_name(n, fs).is_ok());
            } else {
                assert_eq!(check_name(n, fs), Err(NameProblem::NotUnicode), "{fs}");
            }
        }
        assert_eq!(
            check_name(OsStr::from_bytes(b"\xff\0"), FsFamily::Ext4),
            Err(NameProblem::ControlChar(0))
        );
        let long = [0xffu8; 256];
        assert!(matches!(
            check_name(OsStr::from_bytes(&long), FsFamily::Ext4),
            Err(NameProblem::NameTooLong { len: 256, .. })
        ));
    }

    #[test]
    fn fat32_size_limit() {
        assert!(!file_too_large(FAT32_MAX_FILE, FsFamily::Fat32));
        assert!(file_too_large(FAT32_MAX_FILE + 1, FsFamily::Fat32));
        assert_eq!(FAT32_MAX_FILE, 4_294_967_295);
        for fs in FsFamily::ALL {
            if fs != FsFamily::Fat32 {
                assert!(!file_too_large(u64::MAX, fs), "{fs}");
            }
        }
    }

    #[test]
    fn check_paths_reports_bad_folder_once() {
        let paths = pb(&["CON/a.mov", "CON/b.mov", "ok/c?.mov", "ok/d.mov"]);
        let issues = check_paths(Path::new("/dest/A001"), &paths, FsFamily::Ntfs, Host::Linux);
        assert_eq!(
            issues,
            vec![
                NameIssue {
                    path: "CON".into(),
                    problem: NameProblem::ReservedName("CON".into())
                },
                NameIssue {
                    path: "ok/c?.mov".into(),
                    problem: NameProblem::IllegalChar('?')
                },
            ]
        );
        assert!(check_paths(Path::new("/d"), &paths, FsFamily::Ext4, Host::Linux).is_empty());
    }

    #[test]
    fn check_paths_rejects_non_normal_components() {
        let issues = check_paths(
            Path::new("/d"),
            &pb(&["a/../b"]),
            FsFamily::Ext4,
            Host::Linux,
        );
        assert_eq!(issues[0].problem, NameProblem::NotAName);
    }

    #[test]
    fn whole_path_length() {
        // 3 folders of 100 chars: 300+ units, over MAX_PATH but fine with \\?\.
        let dir = "d".repeat(100);
        let p = PathBuf::from(format!("{dir}/{dir}/{dir}/clip.mov"));
        let root = Path::new("/dest/A001");
        let short = check_paths(
            root,
            std::slice::from_ref(&p),
            FsFamily::Ntfs,
            Host::Windows { long_paths: false },
        );
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].path, p);
        assert!(matches!(
            short[0].problem,
            NameProblem::PathTooLong { max: 259, .. }
        ));
        assert!(check_paths(
            root,
            std::slice::from_ref(&p),
            FsFamily::Ntfs,
            Host::Windows { long_paths: true }
        )
        .is_empty());
        assert!(
            check_paths(root, std::slice::from_ref(&p), FsFamily::Apfs, Host::MacOs).is_empty()
        );

        // 5 × 250 bytes: over macOS PATH_MAX, under Linux's.
        let dir = "d".repeat(250);
        let p = PathBuf::from([dir.as_str(); 5].join("/"));
        assert_eq!(
            check_paths(root, std::slice::from_ref(&p), FsFamily::Apfs, Host::MacOs).len(),
            1
        );
        assert!(check_paths(root, &[p], FsFamily::Ext4, Host::Linux).is_empty());
    }

    #[test]
    fn host_limits() {
        assert_eq!(Host::MacOs.max_path().0, 1023);
        assert_eq!(Host::Linux.max_path().0, 4095);
        assert_eq!(Host::Windows { long_paths: false }.max_path().0, 259);
        let h = Host::current(true);
        if cfg!(windows) {
            assert_eq!(h, Host::Windows { long_paths: true });
        }
    }

    #[test]
    fn describe_lists_every_path() {
        let paths = pb(&["CON/a.mov", "x/b?.mov", "x/c*.mov", "x/d."]);
        let issues = check_paths(Path::new("/d"), &paths, FsFamily::ExFat, Host::Linux);
        let msg = describe_name_issues(&issues, FsFamily::ExFat);
        for p in ["CON", "x/b?.mov", "x/c*.mov", "x/d."] {
            assert!(msg.contains(p), "{p} missing from:\n{msg}");
        }
        assert!(msg.contains("exFAT"));
        assert!(msg.contains("never renames"));
        assert_eq!(describe_name_issues(&[], FsFamily::Ntfs), "");
    }

    #[test]
    fn describe_escapes_control_chars() {
        let issues = check_paths(Path::new("/d"), &pb(&["a\nb"]), FsFamily::Ntfs, Host::Linux);
        let msg = describe_name_issues(&issues, FsFamily::Ntfs);
        assert!(msg.contains("a\\nb"), "{msg}");
    }

    #[test]
    fn case_collision_in_same_folder() {
        let c = find_collisions(
            &pb(&["A001/clip.MOV", "A001/Clip.mov", "A001/other.mov"]),
            true,
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].kind, CollisionKind::Case);
        let paths: Vec<_> = c[0].entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paths, pb(&["A001/Clip.mov", "A001/clip.MOV"]));
        assert!(c[0].entries.iter().all(|e| !e.is_dir));
        // Case-sensitive destination: no collision.
        assert!(find_collisions(&pb(&["A001/clip.MOV", "A001/Clip.mov"]), false).is_empty());
        // Different folders: no collision.
        assert!(find_collisions(&pb(&["a/clip.mov", "b/CLIP.mov"]), true).is_empty());
    }

    #[test]
    fn folder_collision_merges_trees() {
        let c = find_collisions(&pb(&["DCIM/a.jpg", "dcim/b.jpg"]), true);
        assert_eq!(c.len(), 1);
        assert_eq!(
            c[0].entries,
            vec![
                CollisionEntry {
                    path: "DCIM".into(),
                    is_dir: true
                },
                CollisionEntry {
                    path: "dcim".into(),
                    is_dir: true
                },
            ]
        );
        assert!(c[0].to_string().contains("merged"));
        // Same file under both: reported once, at the folders.
        assert_eq!(
            find_collisions(&pb(&["DCIM/a.jpg", "dcim/a.jpg"]), true).len(),
            1
        );
        // A file colliding with a folder.
        let c = find_collisions(&pb(&["Clip", "clip/x"]), true);
        assert_eq!(c.len(), 1);
        assert_eq!(
            c[0].entries[0],
            CollisionEntry {
                path: "Clip".into(),
                is_dir: false
            }
        );
        assert_eq!(
            c[0].entries[1],
            CollisionEntry {
                path: "clip".into(),
                is_dir: true
            }
        );
    }

    #[test]
    fn unicode_collision_reports_original_bytes() {
        let nfc = "Caf\u{e9}.mov";
        let nfd = "Cafe\u{301}.mov";
        for ci in [false, true] {
            let c = find_collisions(&pb(&[nfc, nfd]), ci);
            assert_eq!(c.len(), 1, "ci={ci}");
            assert_eq!(c[0].kind, CollisionKind::Unicode);
            let got: BTreeSet<_> = c[0].entries.iter().map(|e| e.path.clone()).collect();
            assert_eq!(got, pb(&[nfc, nfd]).into_iter().collect());
            let msg = c[0].to_string();
            assert!(msg.contains("NFC") && msg.contains("NFD"), "{msg}");
            assert!(msg.contains("\\u{301}"), "{msg}");
        }
        let c = find_collisions(&pb(&["CAF\u{c9}", "cafe\u{301}"]), true);
        assert_eq!(c[0].kind, CollisionKind::CaseAndUnicode);
        assert!(find_collisions(&pb(&["CAF\u{c9}", "cafe\u{301}"]), false).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_collisions() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let a = PathBuf::from(OsString::from_vec(b"CLIP\xff".to_vec()));
        let b = PathBuf::from(OsString::from_vec(b"clip\xff".to_vec()));
        assert_eq!(find_collisions(&[a.clone(), b.clone()], true).len(), 1);
        assert!(find_collisions(&[a, b], false).is_empty());
    }

    #[test]
    fn describe_collisions_lists_every_path() {
        let c = find_collisions(&pb(&["x/A.mov", "x/a.mov", "x/a.MOV", "D/1", "d/2"]), true);
        assert_eq!(c.len(), 2);
        let msg = describe_collisions(&c);
        for p in ["x/A.mov", "x/a.mov", "x/a.MOV", "D/", "d/"] {
            assert!(msg.contains(p), "{p} missing from:\n{msg}");
        }
        assert_eq!(describe_collisions(&[]), "");
    }

    #[test]
    fn duplicates_are_not_collisions() {
        assert!(find_collisions(&pb(&["a/b", "a/b"]), true).is_empty());
    }

    fn family() -> impl Strategy<Value = FsFamily> {
        proptest::sample::select(FsFamily::ALL.to_vec())
    }

    /// Characters that make collisions likely: case pairs and accents in
    /// both composed and decomposed form, plus a separator.
    fn tricky_path() -> impl Strategy<Value = String> {
        "[aAeE\u{e9}\u{c9}\u{301}/]{1,6}"
    }

    proptest! {
        #[test]
        fn passing_name_has_no_illegal_chars(name in "\\PC{0,20}|[a:<>\"\\\\|?*. \u{0}-\u{1f}]{1,8}", fs in family()) {
            if check_name(OsStr::new(&name), fs).is_ok() {
                prop_assert!(!name.contains('/') && !name.contains('\0'));
                if fs.windows_rules() {
                    prop_assert!(!name.chars().any(|c| WINDOWS_ILLEGAL.contains(&c) || (c as u32) < 0x20));
                    prop_assert!(!name.ends_with('.') && !name.ends_with(' '));
                    prop_assert!(reserved_device(&name).is_none());
                }
                if fs.finder_colon() {
                    prop_assert!(!name.contains(':'));
                }
            }
        }

        #[test]
        fn safe_names_pass_everywhere(name in "[A-Za-z0-9_-][A-Za-z0-9_.-]{0,60}[A-Za-z0-9_-]", fs in family()) {
            prop_assume!(reserved_device(&name).is_none());
            prop_assert_eq!(check_name(OsStr::new(&name), fs), Ok(()));
        }

        #[test]
        fn reserved_with_any_extension_and_case(
            dev in proptest::sample::select(RESERVED.to_vec()),
            flips in proptest::collection::vec(any::<bool>(), 8),
            ext in "(\\.[a-zA-Z0-9]{1,5}){0,2}",
        ) {
            let stem: String = dev.chars().zip(flips.iter().cycle())
                .map(|(c, &f)| if f { c.to_ascii_lowercase() } else { c }).collect();
            let name = format!("{stem}{ext}");
            for fs in WIN {
                prop_assert!(matches!(check_name(OsStr::new(&name), fs), Err(NameProblem::ReservedName(_))), "{} on {}", name, fs);
            }
            prop_assert!(check_name(OsStr::new(&name), FsFamily::Ext4).is_ok());
        }

        #[test]
        fn nfc_nfd_always_collide(s in "[a-zA-Z\u{e9}\u{fc}\u{c5}\u{f1}\u{d6}\u{301}\u{308}]{1,12}", ci in any::<bool>()) {
            let nfc: String = s.nfc().collect();
            let nfd: String = s.nfd().collect();
            prop_assume!(nfc != nfd);
            let c = find_collisions(&pb(&[&nfc, &nfd]), ci);
            prop_assert_eq!(c.len(), 1);
            prop_assert_eq!(c[0].kind, CollisionKind::Unicode);
        }

        #[test]
        fn collisions_symmetric(a in tricky_path(), b in tricky_path(), ci in any::<bool>()) {
            prop_assert_eq!(find_collisions(&pb(&[&a, &b]), ci), find_collisions(&pb(&[&b, &a]), ci));
        }

        #[test]
        fn collisions_order_independent(
            (orig, shuffled) in proptest::collection::vec(tricky_path(), 0..8)
                .prop_flat_map(|v| (Just(v.clone()), Just(v).prop_shuffle())),
            ci in any::<bool>(),
        ) {
            let a: Vec<PathBuf> = orig.iter().map(PathBuf::from).collect();
            let b: Vec<PathBuf> = shuffled.iter().map(PathBuf::from).collect();
            prop_assert_eq!(find_collisions(&a, ci), find_collisions(&b, ci));
        }

        #[test]
        fn case_variants_collide_only_when_insensitive(s in "[a-z]{1,10}", flips in proptest::collection::vec(any::<bool>(), 10)) {
            let other: String = s.chars().zip(&flips).map(|(c, &f)| if f { c.to_ascii_uppercase() } else { c }).collect();
            prop_assume!(other != s);
            let c = find_collisions(&pb(&[&s, &other]), true);
            prop_assert_eq!(c.len(), 1);
            prop_assert_eq!(c[0].kind, CollisionKind::Case);
            prop_assert!(find_collisions(&pb(&[&s, &other]), false).is_empty());
        }

        #[test]
        fn every_reported_entry_is_an_input_or_its_folder(v in proptest::collection::vec(tricky_path(), 0..8), ci in any::<bool>()) {
            let paths: Vec<PathBuf> = v.iter().map(PathBuf::from).collect();
            for c in find_collisions(&paths, ci) {
                prop_assert!(c.entries.len() >= 2);
                for e in &c.entries {
                    prop_assert!(paths.iter().any(|p| p.starts_with(&e.path)));
                }
            }
        }
    }
}
