//! Property tests for the folder template / token expander (naming.rs):
//! `{date:%…}`, `{n:02}` padding, `{{ }}` escapes, odd token values.
//! Adversarial review ("Lena").

use chrono::NaiveDate;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path};
use wrangle_core::naming::Tokens;

fn tokens(custom: BTreeMap<String, String>) -> Tokens {
    let mut t = Tokens::for_card(
        Path::new("/Volumes/A001"),
        "A001",
        NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
        Some("A".into()),
        &custom,
    );
    // Deterministic built-ins (hostname/user differ per machine).
    t.values.insert("machine".into(), "m".into());
    t.values.insert("operator".into(), "op".into());
    t
}

/// Template fragments, including nasty ones.
fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("{production}".to_string()),
        Just("{shootday:02}".to_string()),
        Just("{shootday:5}".to_string()),
        Just("{reel}".to_string()),
        Just("{date}".to_string()),
        Just("{date:%Y%m%d}".to_string()),
        Just("{date:%Y/%m}".to_string()),
        Just("{date:%}".to_string()),
        Just("{date:%Q}".to_string()),
        Just("{date:..}".to_string()),
        Just("{date:%Y/../%m}".to_string()),
        Just("{evil}".to_string()),
        Just("{{".to_string()),
        Just("}}".to_string()),
        Just("{".to_string()),
        Just("}".to_string()),
        Just("{ reel }".to_string()),
        Just("{reel:}".to_string()),
        Just("{:x}".to_string()),
        Just("/".to_string()),
        Just("\\".to_string()),
        Just("..".to_string()),
        Just(".".to_string()),
        Just(" ".to_string()),
        "[a-zA-Z0-9 _.\\-é🎬]{0,6}",
        // padding widths up to 4 digits (wider ones: see the regression test)
        "[0-9]{1,4}".prop_map(|w| format!("{{shootday:{w}}}")),
        "%[a-zA-Z%:.#\\-_0-9]{1,3}".prop_map(|f| format!("{{date:{f}}}")),
    ]
}

fn evil_value() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("..".to_string()),
        Just(" .. ".to_string()),
        Just(".".to_string()),
        Just("a/b".to_string()),
        Just("a\\b".to_string()),
        Just("".to_string()),
        Just("   ".to_string()),
        Just("{reel}".to_string()),
        Just("\u{0}".to_string()),
        Just("18446744073709551616".to_string()),
        "[ -~]{0,8}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4000, .. ProptestConfig::default() })]

    /// Never panics; a successful expansion is a relative path of plain,
    /// non-empty, trimmed folder names (no `.`/`..`, no separators).
    #[test]
    fn expand_is_total_and_safe(
        parts in proptest::collection::vec(piece(), 0..8),
        evil in evil_value(),
        day in "[0-9]{0,4}",
    ) {
        let mut custom = BTreeMap::new();
        custom.insert("production".to_string(), "Night Shoot".to_string());
        custom.insert("shootday".to_string(), day);
        custom.insert("evil".to_string(), evil);
        let t = tokens(custom);
        let template: String = parts.concat();
        let r = catch_unwind(AssertUnwindSafe(|| t.expand(&template)));
        prop_assert!(r.is_ok(), "expand panicked on {:?}", template);
        if let Ok(Ok(p)) = r {
            prop_assert!(p.is_relative(), "{:?} -> {:?}", template, p);
            for c in p.components() {
                match c {
                    Component::Normal(n) => {
                        let n = n.to_string_lossy();
                        prop_assert!(!n.is_empty() && n.trim() == n, "{:?} -> {:?}", template, p);
                        prop_assert!(!n.contains('/') && !n.contains('\\'), "{:?} -> {:?}", template, p);
                        prop_assert!(n != "." && n != "..", "{:?} -> {:?}", template, p);
                    }
                    other => prop_assert!(false, "{:?} -> component {:?}", template, other),
                }
            }
            // Deterministic.
            prop_assert_eq!(t.expand(&template).unwrap(), p);
        }
    }

    /// `{{`/`}}` always come out as literal braces.
    #[test]
    fn escapes_are_literal(s in "[a-z]{0,5}") {
        let t = tokens(BTreeMap::new());
        let p = t.expand(&format!("{{{{{s}}}}}")).unwrap();
        prop_assert_eq!(p.to_string_lossy().into_owned(), format!("{{{s}}}"));
    }
}

/// A padding width above 65535 (`{shootday:70000}`) panics inside
/// `format!("{n:0width$}")` ("Formatting argument out of range",
/// naming.rs:430). Over the API this kills the connection thread and the
/// user sees "internal error (panic)". It should be a clean error.
#[test]
fn huge_padding_width_is_an_error_not_a_panic() {
    let mut custom = BTreeMap::new();
    custom.insert("shootday".to_string(), "3".to_string());
    let t = tokens(custom);
    for w in ["65536", "70000", "4294967295", "99999999999"] {
        let tpl = format!("{{shootday:{w}}}");
        let r = catch_unwind(AssertUnwindSafe(|| t.expand(&tpl)));
        assert!(
            matches!(r, Ok(Err(_))),
            "{tpl}: expected a clean error, got {r:?}"
        );
    }
}
