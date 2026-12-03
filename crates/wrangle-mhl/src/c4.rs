//! Minimal C4 ID (SMPTE ST 2114): SHA-512, base58, `c4` prefix, 90 chars.
//!
//! ASC MHL uses C4 to reference generation files from the chain file and from
//! parent histories, so this crate carries its own copy.

use sha2::{Digest, Sha512};
use std::io::{self, Read};
use std::path::Path;

const CHARSET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const ID_LEN: usize = 90;

/// C4 ID of a byte slice.
pub fn c4_of_bytes(data: &[u8]) -> String {
    let mut hasher = Sha512::new();
    hasher.update(data);
    encode(&hasher.finalize())
}

/// C4 ID of a file's contents.
pub fn c4_of_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode(&hasher.finalize()))
}

/// Passes bytes through to `inner` while computing their C4 ID. Works as a
/// reader tee or a writer tee.
pub(crate) struct C4Tee<T> {
    pub(crate) inner: T,
    hasher: Sha512,
}

impl<T> C4Tee<T> {
    pub(crate) fn new(inner: T) -> Self {
        C4Tee {
            inner,
            hasher: Sha512::new(),
        }
    }

    pub(crate) fn c4(&self) -> String {
        encode(&self.hasher.clone().finalize())
    }
}

impl<R: Read> Read for C4Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

impl<W: io::Write> io::Write for C4Tee<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Base58-encodes a 64-byte digest as a C4 ID.
fn encode(digest: &[u8]) -> String {
    // Big-endian big integer, repeatedly divided by 58.
    let mut num: Vec<u8> = digest.to_vec();
    let mut digits: Vec<u8> = Vec::with_capacity(ID_LEN);
    while num.iter().any(|&b| b != 0) {
        let mut rem: u32 = 0;
        for byte in num.iter_mut() {
            let acc = (rem << 8) | u32::from(*byte);
            *byte = (acc / 58) as u8;
            rem = acc % 58;
        }
        digits.push(CHARSET[rem as usize]);
    }
    let mut out = String::with_capacity(ID_LEN);
    out.push_str("c4");
    for _ in digits.len()..ID_LEN - 2 {
        out.push('1');
    }
    out.extend(digits.iter().rev().map(|&c| c as char));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values computed with ascmhl 1.2 (`ascmhl.hasher.hash_data(data, "c4")`).
    #[test]
    fn matches_ascmhl() {
        assert_eq!(
            c4_of_bytes(b""),
            "c459dsjfscH38cYeXXYogktxf4Cd9ibshE3BHUo6a58hBXmRQdZrAkZzsWcbWtDg5oQstpDuni4Hirj75GEmTc1sFT"
        );
        assert_eq!(
            c4_of_bytes(b"hello\n"),
            "c45dkQrAqUiR8WzPGgn6fAGji3VAVeAE7cKVG4G53ou9dTk4Nzb9vFYEwzy9jq5ZKQKM64DMpPpVbYe2bMsZP2yYKi"
        );
        assert_eq!(
            c4_of_bytes(&[0u8; 64]),
            "c43Uh6wQWHFHLVyjHecZWYoggmPPsnof7BKVv5syayb3f491fNBgnae8GgaXnLzfbKCVppj1VE83MJAK6F43EBa6br"
        );
    }

    #[test]
    fn always_90_chars() {
        for i in 0..200u32 {
            assert_eq!(c4_of_bytes(&i.to_le_bytes()).len(), 90);
        }
    }
}
