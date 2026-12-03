//! Ignore patterns (`<ignore><pattern>`), with gitignore ("gitwildmatch")
//! semantics as used by `ascmhl` via `pathspec`. Patterns are matched against
//! paths relative to the history root.

use crate::error::{Error, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::Path;

/// A compiled set of ignore patterns.
#[derive(Debug, Clone)]
pub struct IgnoreSpec {
    patterns: Vec<String>,
    matcher: Gitignore,
}

impl IgnoreSpec {
    pub fn new<I, S>(patterns: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut builder = GitignoreBuilder::new("");
        let mut list: Vec<String> = Vec::new();
        for p in patterns {
            let p = p.into();
            if list.contains(&p) {
                continue;
            }
            builder
                .add_line(None, &p)
                .map_err(|e| Error::IgnorePattern {
                    pattern: p.clone(),
                    message: e.to_string(),
                })?;
            list.push(p);
        }
        let matcher = builder.build().map_err(|e| Error::IgnorePattern {
            pattern: list.join(", "),
            message: e.to_string(),
        })?;
        Ok(IgnoreSpec {
            patterns: list,
            matcher,
        })
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Is the `/`-separated relative `path`, or any of its parent folders,
    /// ignored?
    pub fn is_ignored(&self, path: &str, is_dir: bool) -> bool {
        let p = path.trim_start_matches('/');
        if p.is_empty() {
            return false;
        }
        self.matcher
            .matched_path_or_any_parents(Path::new(p), is_dir)
            .is_ignore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitwildmatch() {
        let s =
            IgnoreSpec::new([".DS_Store", "ascmhl", "ascmhl/", "*.tmp", "/Proxy/", "._*"]).unwrap();
        assert!(s.is_ignored(".DS_Store", false));
        assert!(s.is_ignored("A001/CLIP/.DS_Store", false));
        assert!(s.is_ignored("A001/ascmhl", true));
        assert!(s.is_ignored("A001/ascmhl/0001_x.mhl", false));
        assert!(s.is_ignored("x/y.tmp", false));
        assert!(s.is_ignored("Proxy", true));
        assert!(s.is_ignored("Proxy/a.mov", false));
        assert!(!s.is_ignored("A001/Proxy/a.mov", false));
        assert!(s.is_ignored("A001/._C001.mov", false));
        assert!(!s.is_ignored("A001/C001.mov", false));
    }
}
