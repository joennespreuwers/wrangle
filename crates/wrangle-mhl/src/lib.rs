//! ASC MHL v1.0 chain-of-custody histories, compatible with the `ascmhl`
//! reference implementation.
//!
//! A history lives in an `ascmhl/` folder at the root of a media folder. Each
//! `.mhl` file is one *generation* (a [`HashList`]); `ascmhl_chain.xml`
//! records the C4 ID of every generation so later changes are detectable.
//!
//! Generation files are written and parsed as streams
//! ([`History::start_generation`] / [`GenerationWriter`]), and every
//! recorded hash of a file across all generations is available through
//! [`History::recorded_hashes`]. The [`legacy`] module exports (and reads)
//! the older MHL 1.1 format.
//!
//! This crate works on plain records: relative paths (always `/`-separated
//! in the XML), sizes, modification dates and `(format, value)` hashes. It
//! does no hashing of media itself; [`verify`] takes a caller-supplied hash
//! function.
//!
//! ```no_run
//! use wrangle_mhl::{CreatorInfo, HashList, HashValue, History, MediaHash, ProcessType};
//!
//! let mut history = History::open("/Volumes/RAID/Day03/A001")?;
//! let mut list = HashList::new(CreatorInfo::wrangle("0.1.0"), ProcessType::Transfer);
//! let action = history.classify("Clips/C001.mov", "xxh64", "0123456789abcdef");
//! list.hashes.push(MediaHash::file(
//!     "Clips/C001.mov",
//!     1234,
//!     None,
//!     vec![HashValue::new("xxh64", "0123456789abcdef").with_action(action)],
//! )?);
//! history.write_generation(list)?;
//! # Ok::<(), wrangle_mhl::Error>(())
//! ```

mod c4;
mod error;
mod history;
mod ignore;
pub mod legacy;
mod model;
mod parse;
mod verify;
mod write;

pub use c4::{c4_of_bytes, c4_of_file};
pub use error::{Error, Result};
pub use history::{
    locate_history, lookup_recorded_hashes, ChainIssue, Generation, GenerationWriter, History,
    RecordedHash, ASCMHL_FOLDER, CHAIN_FILE, MAX_MHL_FILE,
};
pub use ignore::IgnoreSpec;
pub use model::{
    is_known_format, local_path, mhl_path, now, timestamp_from_system_time, Author, ChainEntry,
    CreatorInfo, HashAction, HashList, HashListReference, HashValue, MediaHash, ProcessType,
    Timestamp, Tool, DEFAULT_IGNORE_PATTERNS, HASH_FORMATS,
};
pub use parse::{parse_chain, parse_hashlist, parse_hashlist_from};
pub use verify::{
    verify, verify_multi, verify_structure, HashFn, HashMismatch, HistoryChainIssue, MultiHashFn,
    ReadError, ReferenceIssue, SizeMismatch, VerifyOptions, VerifyReport,
};
pub use write::{write_chain, write_hashlist, write_hashlist_to, HashListWriter};

/// Re-export so callers can build [`Timestamp`]s without a direct dependency.
pub use chrono;
