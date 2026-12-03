use super::*;
use std::sync::Arc;

/// The 1 MiB deterministic buffer used by the known vectors. Python:
/// `bytes((i * 31 % 251) for i in range(1 << 20))`.
fn mib() -> Vec<u8> {
    (0..1u64 << 20).map(|i| (i * 31 % 251) as u8).collect()
}

/// `(algo, empty, "abc", mib())`, as rendered in an `.mhl` file.
/// Generated with `ascmhl` 1.2 (`ascmhl.hasher.hash_data`) and, for sha256
/// (which `ascmhl` lacks), Python `hashlib`; MD5/SHA-1/SHA-256 of the MiB
/// buffer also checked with macOS `md5` and `shasum`.
const VECTORS: &[(HashAlgo, &str, &str, &str)] = &[
    (
        HashAlgo::Xxh64,
        "ef46db3751d8e999",
        "44bc2cf5ad770999",
        "7ebb5d09595a796a",
    ),
    (
        HashAlgo::Xxh3,
        "2d06800538d394c2",
        "78af5f94892f3950",
        "09fe1c343d88bef7",
    ),
    (
        HashAlgo::Xxh128,
        "99aa06d3014798d86001c324468d497f",
        "06b05ab6733a618578af5f94892f3950",
        "8aa3419a94a8095609fe1c343d88bef7",
    ),
    (
        HashAlgo::Md5,
        "d41d8cd98f00b204e9800998ecf8427e",
        "900150983cd24fb0d6963f7d28e17f72",
        "e373a6b09e4e6be90477befebeaec06f",
    ),
    (
        HashAlgo::Sha1,
        "da39a3ee5e6b4b0d3255bfef95601890afd80709",
        "a9993e364706816aba3e25717850c26c9cd0d89d",
        "f6ae873976782a4fe8e3060f5cf330f0e91513c7",
    ),
    (
        HashAlgo::Sha256,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "3617860390ce98fe34c1bb89382ea7122d3b6890069e30a078892492ba0c774d",
    ),
    (
        HashAlgo::C4,
        "c459dsjfscH38cYeXXYogktxf4Cd9ibshE3BHUo6a58hBXmRQdZrAkZzsWcbWtDg5oQstpDuni4Hirj75GEmTc1sFT",
        "c45S4rnaTNWonxss1u8LzsaJdEph1AJhWUF4sh2waXKMsutyfAxg4ybUeuXVWS9HdNcEypmeXn8FZGonD4w1rj9DZp",
        // Starts with a padding '1' after the prefix.
        "c41ouUTdYqv8ugKCGL6Y1MjNGsoe9wb76UQcxKagcTChmWadmJHtCq1zUfDnPVFv3VMeUXBwVvfhppv5gktbgbrqJ7",
    ),
];

#[test]
fn every_algo_has_vectors() {
    let covered: Vec<_> = VECTORS.iter().map(|v| v.0).collect();
    assert_eq!(covered, HashAlgo::ALL);
}

#[test]
fn known_vectors() {
    let big = mib();
    for &(algo, empty, abc, m) in VECTORS {
        for (data, want) in [(&b""[..], empty), (b"abc", abc), (&big, m)] {
            let d = algo.digest(data);
            assert_eq!(d.to_mhl_string(), want, "{algo} of {} bytes", data.len());
            assert_eq!(d.bytes.len(), algo.digest_len(), "{algo}");
            assert_eq!(d.algo, algo);
        }
    }
}

#[test]
fn streaming_equals_oneshot() {
    let big = mib();
    for algo in HashAlgo::ALL {
        let one = algo.digest(&big);
        // Odd chunk sizes cross every internal block boundary.
        for size in [1usize, 7, 63, 64, 65, 777, 4096, 1 << 19] {
            let mut h = algo.hasher();
            for chunk in big.chunks(size) {
                h.update(chunk);
            }
            h.update(b"");
            assert_eq!(h.finish(), one, "{algo}, chunks of {size}");
        }
    }
}

#[test]
fn names_round_trip() {
    let want = ["xxh64", "xxh3", "xxh128", "md5", "sha1", "sha256", "c4"];
    for (algo, name) in HashAlgo::ALL.into_iter().zip(want) {
        assert_eq!(algo.name(), name);
        assert_eq!(algo.to_string(), name);
        assert_eq!(name.parse::<HashAlgo>().unwrap(), algo);
        assert_eq!(name.to_uppercase().parse::<HashAlgo>().unwrap(), algo);
        assert_eq!(serde_json::to_string(&algo).unwrap(), format!("\"{name}\""));
        let back: HashAlgo = serde_json::from_str(&format!("\"{name}\"")).unwrap();
        assert_eq!(back, algo);
    }
    assert!("xxh32".parse::<HashAlgo>().is_err());
    assert!(!HashAlgo::Sha256.in_ascmhl());
    assert!(HashAlgo::C4.in_ascmhl());
}

#[test]
fn mhl_string_round_trip() {
    let big = mib();
    for algo in HashAlgo::ALL {
        for data in [&b""[..], b"abc", &big] {
            let d = algo.digest(data);
            let s = d.to_mhl_string();
            assert_eq!(Digest::from_mhl_str(algo, &s).unwrap(), d, "{algo}");
            if algo != HashAlgo::C4 {
                let upper = Digest::from_mhl_str(algo, &s.to_uppercase()).unwrap();
                assert_eq!(upper, d);
            }
        }
    }
}

#[test]
fn c4_edges() {
    let zero = Digest {
        algo: HashAlgo::C4,
        bytes: vec![0; 64],
    };
    let s = zero.to_mhl_string();
    assert_eq!(s, format!("c4{}", "1".repeat(88)));
    assert_eq!(Digest::from_mhl_str(HashAlgo::C4, &s).unwrap(), zero);

    let max = Digest {
        algo: HashAlgo::C4,
        bytes: vec![0xff; 64],
    };
    let s = max.to_mhl_string();
    assert_eq!(s.len(), 90);
    assert_eq!(Digest::from_mhl_str(HashAlgo::C4, &s).unwrap(), max);

    // 58^88 - 1 does not fit in 512 bits.
    let over = format!("c4{}", "z".repeat(88));
    assert!(Digest::from_mhl_str(HashAlgo::C4, &over).is_err());
    assert!(Digest::from_mhl_str(HashAlgo::C4, &s[..89]).is_err());
    assert!(Digest::from_mhl_str(HashAlgo::C4, &format!("C4{}", &s[2..])).is_err());
    assert!(Digest::from_mhl_str(HashAlgo::C4, &format!("c40{}", &s[3..])).is_err());
}

#[test]
fn from_mhl_str_rejects_bad_input() {
    assert!(Digest::from_mhl_str(HashAlgo::Xxh64, "ef46db3751d8e9").is_err());
    assert!(Digest::from_mhl_str(HashAlgo::Xxh64, "ef46db3751d8e99g").is_err());
    assert!(Digest::from_mhl_str(HashAlgo::Md5, "ef46db3751d8e999").is_err());
    assert!(Digest::from_mhl_str(HashAlgo::Xxh64, "ef46db3751d8e9é").is_err());
}

#[test]
fn display_and_serde() {
    let d = HashAlgo::Xxh64.digest(b"abc");
    assert_eq!(d.to_string(), "xxh64:44bc2cf5ad770999");
    let json = serde_json::to_string(&d).unwrap();
    assert_eq!(json, r#"{"algo":"xxh64","bytes":"44bc2cf5ad770999"}"#);
    assert_eq!(serde_json::from_str::<Digest>(&json).unwrap(), d);

    let c4 = HashAlgo::C4.digest(b"abc");
    assert!(c4.to_string().starts_with("c4:c45S4rna"));
    let back: Digest = serde_json::from_str(&serde_json::to_string(&c4).unwrap()).unwrap();
    assert_eq!(back, c4);
}

fn check_multi(mut m: MultiHasher) {
    let big = mib();
    let want: Vec<Digest> = HashAlgo::ALL.iter().map(|a| a.digest(&big)).collect();
    // Same instance, several files in a row: finish must reset.
    for round in 0..3 {
        for (i, chunk) in big.chunks(100_000).enumerate() {
            if i % 2 == 0 {
                m.update(chunk);
            } else {
                m.update_shared(Arc::new(chunk.to_vec()));
            }
        }
        assert_eq!(m.finish(), want, "round {round}");
        let empty: Vec<Digest> = HashAlgo::ALL.iter().map(|a| a.digest(b"")).collect();
        assert_eq!(m.finish(), empty, "round {round}, empty stream");
    }
}

#[test]
fn multi_inline() {
    let m = MultiHasher::new(&HashAlgo::ALL);
    assert!(!m.is_threaded());
    assert_eq!(m.algos(), HashAlgo::ALL);
    check_multi(m);
}

#[test]
fn multi_threaded() {
    for depth in [0, 1, 4] {
        let m = MultiHasher::threaded(&HashAlgo::ALL, depth);
        assert!(m.is_threaded());
        check_multi(m);
    }
}

#[test]
fn multi_empty_and_drop_without_finish() {
    assert!(MultiHasher::new(&[]).finish().is_empty());
    assert!(MultiHasher::threaded(&[], 2).finish().is_empty());
    let mut m = MultiHasher::threaded(&[HashAlgo::Md5, HashAlgo::Xxh3], 2);
    m.update(&mib());
    drop(m); // must not hang or panic
}

#[test]
fn multi_threaded_order_and_duplicates() {
    let algos = [HashAlgo::C4, HashAlgo::Xxh64, HashAlgo::C4];
    let mut m = MultiHasher::threaded(&algos, 2);
    m.update(b"abc");
    let got = m.finish();
    let want: Vec<_> = algos.iter().map(|a| a.digest(b"abc")).collect();
    assert_eq!(got, want);
}
