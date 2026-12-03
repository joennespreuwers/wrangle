//! C4 ID encoding (SMPTE ST 2114 / ASC MHL): the 64-byte SHA-512 read as a
//! big-endian integer, written in base58 with the C4 alphabet, left-padded
//! with `1` (the alphabet's zero) to 88 characters, prefixed with `c4`.

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
/// Total length of a C4 ID, prefix included.
pub const C4_LEN: usize = 90;
const DIGITS: usize = C4_LEN - 2;

/// Encodes a 64-byte SHA-512 digest as a C4 ID.
pub fn encode(sha512: &[u8]) -> String {
    debug_assert_eq!(sha512.len(), 64);
    // Repeated long division of the big-endian number by 58.
    let mut num = sha512.to_vec();
    let mut digits = [ALPHABET[0]; DIGITS];
    for slot in digits.iter_mut().rev() {
        let mut rem: u32 = 0;
        for byte in num.iter_mut() {
            let cur = (rem << 8) | u32::from(*byte);
            *byte = (cur / 58) as u8;
            rem = cur % 58;
        }
        *slot = ALPHABET[rem as usize];
    }
    debug_assert!(num.iter().all(|&b| b == 0), "2^512 < 58^88");
    let mut s = String::with_capacity(C4_LEN);
    s.push_str("c4");
    s.extend(digits.iter().map(|&b| b as char));
    s
}

/// Decodes a C4 ID into the 64-byte SHA-512 digest.
pub fn decode(id: &str) -> Result<Vec<u8>, String> {
    let bad = |why: &str| format!("invalid C4 ID '{id}': {why}");
    if id.len() != C4_LEN {
        return Err(bad("must be 90 characters"));
    }
    let digits = id
        .strip_prefix("c4")
        .ok_or_else(|| bad("missing 'c4' prefix"))?;
    let mut num = [0u8; 64];
    for c in digits.bytes() {
        let d = ALPHABET
            .iter()
            .position(|&a| a == c)
            .ok_or_else(|| bad("character outside the C4 alphabet"))?;
        // num = num * 58 + d
        let mut carry = d as u32;
        for byte in num.iter_mut().rev() {
            let cur = u32::from(*byte) * 58 + carry;
            *byte = cur as u8;
            carry = cur >> 8;
        }
        if carry != 0 {
            return Err(bad("value exceeds 512 bits"));
        }
    }
    Ok(num.to_vec())
}
