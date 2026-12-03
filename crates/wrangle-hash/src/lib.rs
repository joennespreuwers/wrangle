//! Streaming hashers.
//!
//! Supports every hash format of ASC MHL plus SHA-256:
//!
//! | `HashAlgo` | name     | algorithm                     | `.mhl` rendering                       |
//! |------------|----------|-------------------------------|----------------------------------------|
//! | `Xxh64`    | `xxh64`  | XXH64, seed 0                 | 16 lowercase hex, big-endian u64       |
//! | `Xxh3`     | `xxh3`   | XXH3-64, seed 0               | 16 lowercase hex, big-endian u64       |
//! | `Xxh128`   | `xxh128` | XXH3-128, seed 0              | 32 lowercase hex, big-endian u128      |
//! | `Md5`      | `md5`    | MD5                           | 32 lowercase hex                       |
//! | `Sha1`     | `sha1`   | SHA-1                         | 40 lowercase hex                       |
//! | `Sha256`   | `sha256` | SHA-256                       | 64 lowercase hex (not in `ascmhl` 1.2) |
//! | `C4`       | `c4`     | SHA-512 → C4 ID               | `c4` + 88 base58 chars (90 in total)   |
//!
//! The names and the renderings are exactly what the Python reference tool
//! `ascmhl` (1.2) writes; the tests check this against `ascmhl` itself.
//!
//! [`Digest::bytes`] always holds the raw digest (for C4: the 64-byte
//! SHA-512), which is also what `ascmhl` feeds into directory hashes
//! (`bytes_from_string_digest`). Use [`Digest::to_mhl_string`] /
//! [`Digest::from_mhl_str`] for the text form in `.mhl` files.

mod c4;
mod multi;

pub use multi::MultiHasher;

use md5::Digest as _;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgo {
    Xxh64,
    /// XXH3, 64-bit output (`ascmhl` name: `xxh3`).
    Xxh3,
    /// XXH3, 128-bit output (`ascmhl` name: `xxh128`).
    Xxh128,
    Md5,
    Sha1,
    /// Not an `ascmhl` 1.2 hash format: fine for reports and sidecar files,
    /// but `ascmhl` cannot read an `.mhl` that uses it.
    Sha256,
    /// C4 ID: SHA-512, rendered as base58 with a `c4` prefix.
    C4,
}

impl HashAlgo {
    pub const ALL: [HashAlgo; 7] = [
        HashAlgo::Xxh64,
        HashAlgo::Xxh3,
        HashAlgo::Xxh128,
        HashAlgo::Md5,
        HashAlgo::Sha1,
        HashAlgo::Sha256,
        HashAlgo::C4,
    ];

    /// The hash-format name used by ASC MHL / `ascmhl`, the CLI and serde.
    pub fn name(self) -> &'static str {
        match self {
            HashAlgo::Xxh64 => "xxh64",
            HashAlgo::Xxh3 => "xxh3",
            HashAlgo::Xxh128 => "xxh128",
            HashAlgo::Md5 => "md5",
            HashAlgo::Sha1 => "sha1",
            HashAlgo::Sha256 => "sha256",
            HashAlgo::C4 => "c4",
        }
    }

    /// Length of the raw digest in bytes ([`Digest::bytes`]).
    pub fn digest_len(self) -> usize {
        match self {
            HashAlgo::Xxh64 | HashAlgo::Xxh3 => 8,
            HashAlgo::Xxh128 | HashAlgo::Md5 => 16,
            HashAlgo::Sha1 => 20,
            HashAlgo::Sha256 => 32,
            HashAlgo::C4 => 64,
        }
    }

    /// Whether the `ascmhl` reference tool (1.2) knows this hash format.
    /// An `.mhl` written with any other format is not interoperable.
    pub fn in_ascmhl(self) -> bool {
        self != HashAlgo::Sha256
    }

    pub fn hasher(self) -> Hasher {
        let inner = match self {
            HashAlgo::Xxh64 => Inner::Xxh64(xxhash_rust::xxh64::Xxh64::new(0)),
            HashAlgo::Xxh3 => Inner::Xxh3(Box::new(xxhash_rust::xxh3::Xxh3::new())),
            HashAlgo::Xxh128 => Inner::Xxh128(Box::new(xxhash_rust::xxh3::Xxh3::new())),
            HashAlgo::Md5 => Inner::Md5(md5::Md5::new()),
            HashAlgo::Sha1 => Inner::Sha1(sha1::Sha1::new()),
            HashAlgo::Sha256 => Inner::Sha256(Box::new(sha2::Sha256::new())),
            HashAlgo::C4 => Inner::C4(Box::new(sha2::Sha512::new())),
        };
        Hasher(inner)
    }

    /// One-shot hash of `data`.
    pub fn digest(self, data: &[u8]) -> Digest {
        let mut h = self.hasher();
        h.update(data);
        h.finish()
    }
}

impl fmt::Display for HashAlgo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for HashAlgo {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        HashAlgo::ALL
            .into_iter()
            .find(|a| a.name().eq_ignore_ascii_case(s))
            .ok_or_else(|| {
                let names: Vec<_> = HashAlgo::ALL.iter().map(|a| a.name()).collect();
                format!(
                    "unsupported hash algorithm '{s}' (supported: {})",
                    names.join(", ")
                )
            })
    }
}

/// A running hash of one algorithm. Feed it with [`Hasher::update`], then
/// call [`Hasher::finish`].
pub struct Hasher(Inner);

enum Inner {
    Xxh64(xxhash_rust::xxh64::Xxh64),
    Xxh3(Box<xxhash_rust::xxh3::Xxh3>),
    Xxh128(Box<xxhash_rust::xxh3::Xxh3>),
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha256(Box<sha2::Sha256>),
    C4(Box<sha2::Sha512>),
}

impl Hasher {
    pub fn algo(&self) -> HashAlgo {
        match &self.0 {
            Inner::Xxh64(_) => HashAlgo::Xxh64,
            Inner::Xxh3(_) => HashAlgo::Xxh3,
            Inner::Xxh128(_) => HashAlgo::Xxh128,
            Inner::Md5(_) => HashAlgo::Md5,
            Inner::Sha1(_) => HashAlgo::Sha1,
            Inner::Sha256(_) => HashAlgo::Sha256,
            Inner::C4(_) => HashAlgo::C4,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        match &mut self.0 {
            Inner::Xxh64(h) => h.update(data),
            Inner::Xxh3(h) | Inner::Xxh128(h) => h.update(data),
            Inner::Md5(h) => h.update(data),
            Inner::Sha1(h) => h.update(data),
            Inner::Sha256(h) => h.update(data),
            Inner::C4(h) => h.update(data),
        }
    }

    pub fn finish(self) -> Digest {
        let algo = self.algo();
        let bytes = match self.0 {
            // xxHash's canonical form (xxhsum, Python `xxhash.hexdigest()`)
            // is big-endian.
            Inner::Xxh64(h) => h.digest().to_be_bytes().to_vec(),
            Inner::Xxh3(h) => h.digest().to_be_bytes().to_vec(),
            Inner::Xxh128(h) => h.digest128().to_be_bytes().to_vec(),
            Inner::Md5(h) => h.finalize().to_vec(),
            Inner::Sha1(h) => h.finalize().to_vec(),
            Inner::Sha256(h) => h.finalize().to_vec(),
            Inner::C4(h) => h.finalize().to_vec(),
        };
        Digest { algo, bytes }
    }
}

/// A finished hash. `bytes` is the raw digest (see [`HashAlgo::digest_len`]).
///
/// Serde stores `bytes` as lowercase hex for every algorithm (for C4 that is
/// the hex of the SHA-512, not the C4 ID).
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Digest {
    pub algo: HashAlgo,
    /// Lowercase hex.
    #[serde(with = "hex_bytes")]
    #[schemars(with = "String")]
    pub bytes: Vec<u8>,
}

impl Digest {
    /// Lowercase hex of the raw digest bytes.
    pub fn hex(&self) -> String {
        hex_string(&self.bytes)
    }

    /// The digest exactly as ASC MHL / `ascmhl` writes it into an `.mhl`
    /// file: lowercase hex, except C4, which is its C4 ID.
    pub fn to_mhl_string(&self) -> String {
        match self.algo {
            HashAlgo::C4 => c4::encode(&self.bytes),
            _ => self.hex(),
        }
    }

    /// Parses a digest as written in an `.mhl` file (inverse of
    /// [`Digest::to_mhl_string`]). Hex is accepted in either case.
    pub fn from_mhl_str(algo: HashAlgo, s: &str) -> Result<Digest, String> {
        let bytes = match algo {
            HashAlgo::C4 => c4::decode(s)?,
            _ => parse_hex(s)?,
        };
        if bytes.len() != algo.digest_len() {
            return Err(format!(
                "{algo} digest '{s}' has {} bytes, expected {}",
                bytes.len(),
                algo.digest_len()
            ));
        }
        Ok(Digest { algo, bytes })
    }
}

/// `algo:value`, where value is [`Digest::to_mhl_string`].
impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algo.name(), self.to_mhl_string())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn hex_string(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[usize::from(b >> 4)] as char);
        s.push(HEX[usize::from(b & 0xf)] as char);
    }
    s
}

fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return Err(format!("invalid hex digest '{s}'"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| format!("invalid hex digest '{s}'"))
        })
        .collect()
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::hex_string(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        super::parse_hex(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests;
