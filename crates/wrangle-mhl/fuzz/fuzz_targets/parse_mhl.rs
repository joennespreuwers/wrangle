//! Fuzzes the `.mhl` and chain parsers. Anything that parses must
//! re-serialize (or be rejected cleanly) and re-parse to the same value.
//!
//! cargo +nightly fuzz run parse_mhl   (from crates/wrangle-mhl)
#![no_main]

use libfuzzer_sys::fuzz_target;
use wrangle_mhl::{parse_chain, parse_hashlist, write_chain, write_hashlist};

fuzz_target!(|data: &[u8]| {
    if let Ok(list) = parse_hashlist(data) {
        if let Ok(bytes) = write_hashlist(&list) {
            let again = parse_hashlist(&bytes).expect("re-parse of written hash list");
            assert_eq!(write_hashlist(&again).expect("re-write"), bytes);
        }
    }
    if let Ok(chain) = parse_chain(data) {
        if let Ok(bytes) = write_chain(&chain) {
            let again = parse_chain(&bytes).expect("re-parse of written chain");
            assert_eq!(again, chain);
        }
    }
});
