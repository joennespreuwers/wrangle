//! Streaming hashers.
//!
//! Phase 0 ships xxh64 only (seed 0, the ASC MHL convention). The digest is
//! rendered as 16 lowercase hex characters of the big-endian u64, which is how
//! ASC MHL and `xxhsum` print it.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgo {
    Xxh64,
}

impl HashAlgo {
    pub fn name(self) -> &'static str {
        match self {
            HashAlgo::Xxh64 => "xxh64",
        }
    }

    pub fn hasher(self) -> Hasher {
        match self {
            HashAlgo::Xxh64 => Hasher::Xxh64(xxhash_rust::xxh64::Xxh64::new(0)),
        }
    }
}

impl std::str::FromStr for HashAlgo {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "xxh64" => Ok(HashAlgo::Xxh64),
            other => Err(format!(
                "unsupported hash algorithm '{other}' (phase 0 supports: xxh64)"
            )),
        }
    }
}

pub enum Hasher {
    Xxh64(xxhash_rust::xxh64::Xxh64),
}

impl Hasher {
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Xxh64(h) => h.update(data),
        }
    }

    pub fn finish(self) -> Digest {
        match self {
            Hasher::Xxh64(h) => Digest {
                algo: HashAlgo::Xxh64,
                bytes: h.digest().to_be_bytes().to_vec(),
            },
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Digest {
    pub algo: HashAlgo,
    #[serde(with = "hex_bytes")]
    pub bytes: Vec<u8>,
}

impl Digest {
    pub fn hex(&self) -> String {
        self.bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algo.name(), self.hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if s.len() % 2 != 0 {
            return Err(serde::de::Error::custom("odd-length hex"));
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(serde::de::Error::custom))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xxh64_known_vectors() {
        // Reference values from `xxhsum -H1` (seed 0).
        let mut h = HashAlgo::Xxh64.hasher();
        h.update(b"");
        assert_eq!(h.finish().hex(), "ef46db3751d8e999");

        let mut h = HashAlgo::Xxh64.hasher();
        h.update(b"abc");
        assert_eq!(h.finish().hex(), "44bc2cf5ad770999");
    }

    #[test]
    fn streaming_equals_oneshot() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut a = HashAlgo::Xxh64.hasher();
        a.update(&data);
        let mut b = HashAlgo::Xxh64.hasher();
        for chunk in data.chunks(777) {
            b.update(chunk);
        }
        assert_eq!(a.finish(), b.finish());
    }
}
