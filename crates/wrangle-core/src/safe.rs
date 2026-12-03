//! The SAFE TO FORMAT rule (plan §3.7).
//!
//! A card is safe to format only when ALL of these hold:
//! * at least N verified copies (mode `dest` or `source+dest`),
//! * on at least N distinct physical devices (two folders on one drive, or
//!   two volumes in one APFS container, count once; unknown identities count
//!   as the same device; a copy on the card's own device does not count),
//! * every file of the scan verified on each counted copy, zero failures
//!   anywhere,
//! * an MHL generation written on each counted copy,
//! * the source unchanged between the scan and the end of verification.
//!
//! Otherwise the verdict is NOT SAFE with every reason that applies.

use crate::engine::{Ctx, StopReason};
use crate::journal::{DestState, FdState};
use crate::VerifyMode;
use serde::Serialize;
use wrangle_io::{same_physical, DeviceSet};

#[derive(Debug, Clone, Serialize)]
pub struct SafeToFormat {
    pub safe: bool,
    /// Copies needed (the job's `min_copies`).
    pub required: usize,
    /// Verified copies with an MHL that count: on distinct physical devices,
    /// not on the source's device.
    pub counted_copies: usize,
    /// Empty when safe.
    pub reasons: Vec<String>,
}

/// `devices[d]` = destination `d`'s physical devices (`None`: lookup failed).
pub(crate) fn evaluate(
    ctx: &Ctx,
    source_devices: Option<&DeviceSet>,
    devices: &[Option<DeviceSet>],
    source_unchanged: Result<(), String>,
) -> SafeToFormat {
    let data = &ctx.data;
    let required = data.job.options.min_copies.max(1);
    let mut reasons = Vec::new();

    match &ctx.stop {
        Some(StopReason::Cancelled) => reasons.push("the job was cancelled".to_string()),
        Some(StopReason::Paused(r)) => reasons.push(format!("the job is not finished ({r})")),
        None => {}
    }
    if data.job.mode == VerifyMode::Inline {
        reasons.push("inline mode does not read the copies back: nothing is verified".into());
    }
    let src_bad = data
        .files
        .iter()
        .filter(|f| f.source_error.is_some())
        .count();
    if src_bad > 0 {
        reasons.push(format!("{src_bad} file(s) have source problems"));
    }
    let failed = data
        .files
        .iter()
        .flat_map(|f| &f.dests)
        .filter(|fd| fd.state == FdState::Failed)
        .count();
    if failed > 0 {
        reasons.push(format!("{failed} copy/copies FAILED"));
    }
    if data.job.mode == VerifyMode::SourceDest {
        let unread = data
            .files
            .iter()
            .filter(|f| f.source_verify_hash.is_none())
            .count();
        if unread > 0 && src_bad == 0 {
            reasons.push(format!("{unread} file(s) not yet re-read from the source"));
        }
    }
    if let Err(e) = source_unchanged {
        reasons.push(e);
    }

    // Destinations that are complete: every file verified, MHL written.
    let mut complete = Vec::new();
    for (d, row) in data.dests.iter().enumerate() {
        let name = format!("destination {d} ({})", row.root.display());
        if row.state != DestState::Active {
            reasons.push(format!(
                "{name} is {}",
                row.reason.as_deref().unwrap_or("unavailable")
            ));
            continue;
        }
        let verified = data
            .files
            .iter()
            .filter(|f| f.dests[d].state == FdState::Verified)
            .count();
        if verified < data.files.len() {
            reasons.push(format!(
                "{name}: {verified} of {} files verified",
                data.files.len()
            ));
            continue;
        }
        if row.mhl.is_empty() {
            reasons.push(format!("{name}: no MHL written"));
            continue;
        }
        complete.push(d);
    }

    // Distinct physical devices, never the source's own.
    let mut counted: Vec<&DeviceSet> = Vec::new();
    let mut unknown = false;
    for d in complete {
        let name = format!("destination {d}");
        let Some(set) = devices.get(d).and_then(|s| s.as_ref()) else {
            reasons.push(format!(
                "{name}: its physical device could not be identified"
            ));
            continue;
        };
        unknown |= set.has_unknown();
        if let Some(src) = source_devices {
            if same_physical(src, set) {
                reasons.push(format!(
                    "{name} is on the same physical device as the source: not a backup"
                ));
                continue;
            }
        }
        if counted.iter().any(|c| same_physical(c, set)) {
            reasons.push(format!(
                "{name} is on the same physical device as another copy: counts once"
            ));
            continue;
        }
        counted.push(set);
    }
    if counted.len() < required {
        let mut r = format!(
            "{} verified cop{} on distinct physical devices, {required} needed",
            counted.len(),
            if counted.len() == 1 { "y" } else { "ies" }
        );
        if unknown {
            r.push_str(" (devices of unknown identity count as one)");
        }
        reasons.push(r);
    }

    // Only the reasons matter once the count is short; keep them all.
    let safe = counted.len() >= required && reasons.is_empty();
    SafeToFormat {
        safe,
        required,
        counted_copies: counted.len(),
        reasons: if safe { Vec::new() } else { reasons },
    }
}
