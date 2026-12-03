use std::path::PathBuf;

/// Errors from reading, writing or verifying ASC MHL histories.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("write failed: {0}")]
    Write(#[source] std::io::Error),
    #[error("generation {0} was started on a history that has since changed")]
    StaleGeneration(u32),
    #[error("malformed MHL XML: {0}")]
    Parse(String),
    #[error("invalid relative path {0:?}")]
    InvalidPath(String),
    #[error("unsupported hash format {0:?} (ASC MHL allows c4, md5, sha1, xxh128, xxh3, xxh64)")]
    UnsupportedHashFormat(String),
    #[error("text cannot be stored in XML: {0:?}")]
    InvalidXmlText(String),
    #[error("invalid ignore pattern {pattern:?}: {message}")]
    IgnorePattern { pattern: String, message: String },
    #[error("no ASC MHL history at {0}")]
    NoHistory(PathBuf),
    #[error("history at {0} has generations but no ascmhl_chain.xml")]
    MissingChain(PathBuf),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn io_err(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.into();
    move |source| Error::Io { path, source }
}
