//! `wrangle find`: catalogue search across every job ever run.

use std::process::ExitCode;
use wrangle_api::client::Client;
use wrangle_api::{method, CatalogueHit, SearchParams};

pub fn find(c: &mut Client, query: &str, limit: usize, json: bool) -> ExitCode {
    let hits: Vec<CatalogueHit> = match c.call(
        method::CATALOG_SEARCH,
        &SearchParams {
            query: query.to_string(),
            limit: Some(limit.max(1) as u32),
        },
    ) {
        Ok(h) => h,
        Err(e) => return crate::conn::fail(&format!("cannot search the catalogue: {e}"), json),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&hits).expect("json"));
        return ExitCode::SUCCESS;
    }
    if hits.is_empty() {
        println!("no clip matching {query:?} in any job");
        // Not found is an answer, not an error; scripts check the output.
        return ExitCode::SUCCESS;
    }
    for h in &hits {
        println!("{}  ({})", h.path, crate::human(h.size as f64));
        println!(
            "  from {}  job {} ({}, {})",
            h.source,
            h.job_id,
            wrangle_report::local_time(h.job_created_unix),
            h.job_phase
        );
        if let Some(first) = h.hashes.first() {
            println!("  {first}");
        }
        for c in &h.copies {
            let drive = if c.devices.is_empty() {
                String::new()
            } else {
                format!("  [{}]", c.devices.join(" + "))
            };
            let dest = if c.destination_state == "active" {
                String::new()
            } else {
                format!(" (destination {})", c.destination_state)
            };
            println!("    {:<8} {}{dest}{drive}", c.state, c.root);
        }
    }
    if hits.len() == limit {
        println!("(first {limit} matches; use -n for more)");
    }
    ExitCode::SUCCESS
}
