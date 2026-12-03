//! Folder-naming tokens and TOML presets (plan §4).
//!
//! A template such as `{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}`
//! builds the folders **between** a destination and the card folder. The
//! card's own structure below it is never renamed or reorganised.
//!
//! * `{name}` inserts a token, `{name:fmt}` formats it: `strftime` for
//!   `date`, zero padding (`{shootday:02}`) for numbers. `{{` and `}}` are
//!   literal braces.
//! * Built-in tokens: `date` (the shoot day: `--date`, not trusted from
//!   the laptop clock alone), `source_name` / `card_label` (the card folder
//!   name), `reel` (defaults to the card label), `camera` (from the
//!   preset's label rules, or a token), `machine`, `operator` (defaults to
//!   the OS user). Any other token is a custom one from the preset or the
//!   command line.
//! * A token value may not contain a path separator, and every resulting
//!   folder name is checked against the destination filesystem in
//!   preflight.

use chrono::NaiveDate;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A preset file (TOML). Every field is optional; the command line wins.
///
/// ```toml
/// name = "Feature"
/// color = "#e8590c"
/// path = "{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}"
/// destinations = ["/Volumes/SHUTTLE_1", "/Volumes/RAID_01"]
/// mode = "source+dest"
/// hash = ["xxh64", "md5"]
/// copies = 2
/// legacy_mhl = true
/// reports = ["txt", "csv", "json"]
/// card_pattern = "^[A-Z]\\d{3}$"   # warn when a card label doesn't match
///
/// [tokens]
/// production = "NightShoot"
/// shootday = "3"
///
/// [[camera_rules]]                 # first match wins
/// pattern = "^A\\d{3}"
/// camera = "A"
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub name: Option<String>,
    /// Display colour for UIs (`#rrggbb`).
    pub color: Option<String>,
    /// Folder template between each destination and the card folder.
    pub path: Option<String>,
    #[serde(default)]
    pub destinations: Vec<PathBuf>,
    pub mode: Option<String>,
    pub hash: Option<Vec<String>>,
    pub copies: Option<usize>,
    pub legacy_mhl: Option<bool>,
    pub reports: Option<Vec<String>>,
    /// A regex the card label should match (reel-name typo guard, §5.5).
    pub card_pattern: Option<String>,
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    #[serde(default)]
    pub camera_rules: Vec<CameraRule>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraRule {
    /// Regex on the card label, e.g. `^A\d{3}`.
    pub pattern: String,
    pub camera: String,
}

impl Preset {
    pub fn load(path: &Path) -> Result<Preset, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read preset {}: {e}", path.display()))?;
        Preset::parse(&text).map_err(|e| format!("preset {}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Preset, String> {
        let p: Preset = toml::from_str(text).map_err(|e| e.to_string())?;
        for r in &p.camera_rules {
            regex::Regex::new(&r.pattern)
                .map_err(|e| format!("camera rule {:?}: {e}", r.pattern))?;
        }
        if let Some(c) = &p.card_pattern {
            regex::Regex::new(c).map_err(|e| format!("card_pattern {c:?}: {e}"))?;
        }
        if let Some(t) = &p.path {
            parse_template(t)?;
        }
        Ok(p)
    }

    /// The camera for a card label, from the first matching rule.
    pub fn camera_for(&self, label: &str) -> Option<String> {
        self.camera_rules.iter().find_map(|r| {
            regex::Regex::new(&r.pattern)
                .ok()
                .filter(|re| re.is_match(label))
                .map(|_| r.camera.clone())
        })
    }

    /// A warning if the card label doesn't match `card_pattern`.
    pub fn check_card_label(&self, label: &str) -> Option<String> {
        let pat = self.card_pattern.as_ref()?;
        let re = regex::Regex::new(pat).ok()?;
        (!re.is_match(label)).then(|| {
            format!("card label {label:?} does not match the preset's pattern {pat:?}: a typo?")
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Token { name: String, fmt: Option<String> },
}

fn parse_template(t: &str) -> Result<Vec<Piece>, String> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '{' if it.peek() == Some(&'{') => {
                it.next();
                text.push('{');
            }
            '}' if it.peek() == Some(&'}') => {
                it.next();
                text.push('}');
            }
            '{' => {
                let mut inner = String::new();
                loop {
                    match it.next() {
                        Some('}') => break,
                        Some(ch) => inner.push(ch),
                        None => return Err(format!("unclosed {{ in template {t:?}")),
                    }
                }
                let (name, fmt) = match inner.split_once(':') {
                    Some((n, f)) => (n.trim().to_string(), Some(f.to_string())),
                    None => (inner.trim().to_string(), None),
                };
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    return Err(format!("bad token name {{{inner}}} in template {t:?}"));
                }
                if !text.is_empty() {
                    out.push(Piece::Text(std::mem::take(&mut text)));
                }
                out.push(Piece::Token { name, fmt });
            }
            '}' => {
                return Err(format!(
                    "stray }} in template {t:?} (use }}}} for a literal)"
                ))
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    Ok(out)
}

/// Token values for one job.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub values: BTreeMap<String, String>,
    /// The shoot day for `{date}`.
    pub date: NaiveDate,
}

impl Tokens {
    /// Built-ins for a card, then `custom` on top (preset tokens, then
    /// command-line tokens: later wins).
    pub fn for_card(
        source: &Path,
        date: NaiveDate,
        camera: Option<String>,
        custom: &BTreeMap<String, String>,
    ) -> Tokens {
        let label = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut v = BTreeMap::new();
        v.insert("source_name".into(), label.clone());
        v.insert("card_label".into(), label.clone());
        v.insert("reel".into(), label);
        v.insert(
            "machine".into(),
            hostname().unwrap_or_else(|| "machine".into()),
        );
        v.insert(
            "operator".into(),
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_default(),
        );
        if let Some(c) = camera {
            v.insert("camera".into(), c);
        }
        for (k, val) in custom {
            v.insert(k.clone(), val.clone());
        }
        Tokens { values: v, date }
    }

    /// Expands `template` into a relative folder path.
    pub fn expand(&self, template: &str) -> Result<PathBuf, String> {
        let mut s = String::new();
        for p in parse_template(template)? {
            match p {
                Piece::Text(t) => s.push_str(&t),
                Piece::Token { name, fmt } => s.push_str(&self.value(&name, fmt.as_deref())?),
            }
        }
        let mut out = PathBuf::new();
        for part in s.split(['/', '\\']) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if part == "." || part == ".." {
                return Err(format!(
                    "template {template:?} expands to {s:?}: '{part}' is not a folder name"
                ));
            }
            out.push(part);
        }
        Ok(out)
    }

    fn value(&self, name: &str, fmt: Option<&str>) -> Result<String, String> {
        let v = if name == "date" {
            let f = fmt.unwrap_or("%Y%m%d");
            let mut out = String::new();
            use std::fmt::Write as _;
            write!(out, "{}", self.date.format(f))
                .map_err(|_| format!("bad date format {f:?} in {{date:{f}}}"))?;
            return Ok(out);
        } else {
            self.values.get(name).cloned().ok_or_else(|| {
                let known: Vec<&str> = self
                    .values
                    .keys()
                    .map(String::as_str)
                    .chain(["date"])
                    .collect();
                format!(
                    "token {{{name}}} has no value (set it with --token {name}=… or in the preset); \
                     known: {}",
                    known.join(", ")
                )
            })?
        };
        if v.contains(['/', '\\']) {
            return Err(format!(
                "token {{{name}}} = {v:?} contains a path separator"
            ));
        }
        match fmt {
            None => Ok(v),
            Some(f) if !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()) => {
                let width: usize = f.parse().unwrap_or(0);
                match v.trim().parse::<u64>() {
                    Ok(n) => Ok(format!("{n:0width$}")),
                    Err(_) => Err(format!(
                        "token {{{name}:{f}}} pads numbers, but {name} = {v:?}"
                    )),
                }
            }
            Some(f) => Err(format!("unknown format {{{name}:{f}}}")),
        }
    }
}

fn hostname() -> Option<String> {
    // Avoid a dependency: the OS reports it in the environment on Windows,
    // and `hostname` exists on macOS and Linux.
    if let Ok(h) = std::env::var("COMPUTERNAME") {
        return Some(h);
    }
    let out = std::process::Command::new("hostname").output().ok()?;
    let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!h.is_empty()).then_some(h)
}

/// Parses `YYYY-MM-DD` (or `YYYYMMDD`).
pub fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y%m%d"))
        .map_err(|_| format!("bad date {s:?}: use YYYY-MM-DD"))
}

/// Today in local time.
pub fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks() -> Tokens {
        let mut custom = BTreeMap::new();
        custom.insert("production".into(), "Night Shoot".into());
        custom.insert("shootday".into(), "3".into());
        Tokens::for_card(
            Path::new("/Volumes/A003"),
            NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            Some("A".into()),
            &custom,
        )
    }

    #[test]
    fn expands_tokens_dates_and_padding() {
        let p = toks()
            .expand("{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}/{reel}")
            .unwrap();
        assert_eq!(p, PathBuf::from("Night Shoot/20261203_Day03/A/A003"));
        assert_eq!(toks().expand("{date}").unwrap(), PathBuf::from("20261203"));
        assert_eq!(toks().expand("{{x}}").unwrap(), PathBuf::from("{x}"));
    }

    #[test]
    fn errors_are_specific() {
        assert!(toks()
            .expand("{nope}")
            .unwrap_err()
            .contains("--token nope="));
        assert!(toks()
            .expand("{production:02}")
            .unwrap_err()
            .contains("pads numbers"));
        assert!(toks().expand("{oops").unwrap_err().contains("unclosed"));
        assert!(toks()
            .expand("a/../b")
            .unwrap_err()
            .contains("not a folder name"));
        let mut t = toks();
        t.values.insert("bad".into(), "a/b".into());
        assert!(t.expand("{bad}").unwrap_err().contains("path separator"));
    }

    #[test]
    fn preset_parses_and_applies_rules() {
        let p = Preset::parse(
            r#"
            name = "Feature"
            path = "{production}/{camera}"
            hash = ["xxh64", "md5"]
            card_pattern = '^[A-Z]\d{3}$'
            [tokens]
            production = "X"
            [[camera_rules]]
            pattern = '^A\d{3}'
            camera = "A"
            [[camera_rules]]
            pattern = '^B'
            camera = "B"
            "#,
        )
        .unwrap();
        assert_eq!(p.camera_for("A003").as_deref(), Some("A"));
        assert_eq!(p.camera_for("B001").as_deref(), Some("B"));
        assert_eq!(p.camera_for("Z1"), None);
        assert!(p.check_card_label("A003").is_none());
        assert!(p.check_card_label("A03").is_some());
        assert!(
            Preset::parse("bogus = 1").is_err(),
            "unknown keys are rejected"
        );
        assert!(Preset::parse("path = \"{x\"").is_err());
    }
}
