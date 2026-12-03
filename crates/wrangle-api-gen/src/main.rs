//! `wrangle-api-gen`: writes and checks the API's generated files.
//!
//! - `write` (default): `api/wrangle-api.schema.json` and the Swift types.
//! - `check`: fails when either file differs from what the Rust types
//!   produce (drift), or when the schema is not an additive change of every
//!   frozen schema in `api/frozen/`.
//! - `freeze`: copies the current schema to `api/frozen/<version>.schema.json`.

mod compat;
mod swift;

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

const SCHEMA: &str = "api/wrangle-api.schema.json";
const SWIFT: &str = "macos/WrangleAPI/Sources/WrangleAPI/API.swift";
const FROZEN: &str = "api/frozen";

fn generated() -> Result<(String, String)> {
    let schema = wrangle_api::schema();
    let mut json = serde_json::to_string_pretty(&schema)?;
    json.push('\n');
    let swift = swift::generate(&schema)?;
    Ok((json, swift))
}

fn main() -> Result<()> {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "write".into());
    let root = root();
    match cmd.as_str() {
        "write" => {
            let (json, swift) = generated()?;
            for (rel, text) in [(SCHEMA, json), (SWIFT, swift)] {
                let p = root.join(rel);
                std::fs::create_dir_all(p.parent().expect("parent"))?;
                std::fs::write(&p, text).with_context(|| p.display().to_string())?;
                println!("wrote {rel}");
            }
        }
        "check" => {
            let (json, swift) = generated()?;
            let mut bad = Vec::new();
            for (rel, text) in [(SCHEMA, &json), (SWIFT, &swift)] {
                let on_disk = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
                if on_disk.replace("\r\n", "\n") != *text {
                    bad.push(format!(
                        "{rel} is out of date: run `cargo run -p wrangle-api-gen` and commit it"
                    ));
                }
            }
            let current: serde_json::Value = serde_json::from_str(&json)?;
            let mut frozen = 0;
            if let Ok(dir) = std::fs::read_dir(root.join(FROZEN)) {
                for e in dir.flatten() {
                    let old: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(e.path())?)
                            .with_context(|| e.path().display().to_string())?;
                    frozen += 1;
                    for err in compat::check(&old, &current) {
                        bad.push(format!(
                            "not additive vs {}: {err}",
                            e.file_name().to_string_lossy()
                        ));
                    }
                }
            }
            if !bad.is_empty() {
                for b in &bad {
                    eprintln!("{b}");
                }
                bail!("{} API problem(s)", bad.len());
            }
            println!("API files up to date; additive against {frozen} frozen schema(s)");
        }
        "freeze" => {
            let (json, _) = generated()?;
            let p = root
                .join(FROZEN)
                .join(format!("{}.schema.json", wrangle_api::API_VERSION));
            if p.exists() {
                bail!(
                    "{} already exists: a frozen schema never changes",
                    p.display()
                );
            }
            std::fs::create_dir_all(p.parent().expect("parent"))?;
            std::fs::write(&p, json)?;
            println!("froze {}", p.display());
        }
        other => bail!("unknown command {other:?} (write, check, freeze)"),
    }
    Ok(())
}
