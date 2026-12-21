//! The SAFE TO FORMAT rule (plan §3.7).
//!
//! A card is safe to format only when ALL of these hold:
//! * at least N verified copies (mode `dest` or `source+dest`),
//! * on at least N distinct physical devices (two folders on one drive, or
//!   two volumes in one APFS container, count once; unknown identities count
//!   as the same device unless someone signs off (initials, recorded in the
//!   report) that they are separate drives; a disk image counts as the drive
//!   that holds it, and as every drive when that one can't be found; a copy
//!   on the card's own device does not count),
//! * the whole source was copied, not a selection of it,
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

#[derive(Debug, Clone, Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct SafeToFormat {
    pub safe: bool,
    /// Copies needed (the job's `min_copies`).
    pub required: usize,
    /// Verified copies with an MHL that count: on distinct physical devices,
    /// not on the source's device.
    pub counted_copies: usize,
    /// Empty when safe.
    pub reasons: Vec<String>,
    /// Initials of whoever signed off on counting drives of unknown identity
    /// as separate devices, when that sign-off was given for the job.
    pub unknown_devices_sign_off: Option<String>,
    /// Copies that only count because of that sign-off.
    pub counted_on_sign_off: Vec<String>,
}

/// Which complete destinations count as separate physical copies. Returns
/// (counted destinations, any unknown identity seen, reasons for the rest).
fn count_devices(
    complete: &[usize],
    source_devices: Option<&DeviceSet>,
    devices: &[Option<DeviceSet>],
    signed: bool,
) -> (Vec<usize>, bool, Vec<String>) {
    let empty = DeviceSet::new();
    let mut reasons = Vec::new();
    let mut counted: Vec<(usize, &DeviceSet)> = Vec::new();
    let mut unknown = false;
    // Without the card's device, no copy is known not to be on the card.
    if source_devices.is_none() && !signed {
        reasons.push(
            "the card's physical device could not be identified, so no copy is known to be \
             on another drive"
                .to_string(),
        );
        return (Vec::new(), true, reasons);
    }
    for &d in complete {
        let name = format!("destination {}", d + 1);
        let set = match devices.get(d).and_then(|s| s.as_ref()) {
            Some(set) => set,
            None if signed => &empty,
            None => {
                reasons.push(format!(
                    "{name}: its physical device could not be identified"
                ));
                continue;
            }
        };
        unknown |= set.has_unknown();
        if set.has_unknown() && !signed {
            reasons.push(format!(
                "{name}: its physical drive can't be identified, so it may be the card's own \
                 drive or the drive of another copy"
            ));
            continue;
        }
        if let Some(src) = source_devices {
            if same_device(src, set, signed) {
                reasons.push(format!(
                    "{name} is on the same physical device as the source: not a backup"
                ));
                continue;
            }
        }
        if counted.iter().any(|(_, c)| same_device(c, set, signed)) {
            reasons.push(format!(
                "{name} is on the same physical device as another copy: counts once"
            ));
            continue;
        }
        counted.push((d, set));
    }
    (
        counted.into_iter().map(|(d, _)| d).collect(),
        unknown,
        reasons,
    )
}

/// `same_physical`, except that after a sign-off a device of unknown
/// identity is taken to be its own drive: two sets are the same only if they
/// share a device that was positively identified.
fn same_device(a: &DeviceSet, b: &DeviceSet, signed: bool) -> bool {
    if signed {
        wrangle_io::same_physical_signed(a, b)
    } else {
        same_physical(a, b)
    }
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
    let sign_off = data
        .job
        .options
        .unknown_devices_sign_off
        .clone()
        .filter(|s| !s.trim().is_empty());
    let signed = sign_off.is_some();
    let mut on_sign_off = Vec::new();
    let mut reasons = Vec::new();

    if !data.job.options.selection.is_empty() {
        reasons.push("only selected files were copied, not the whole card".to_string());
    }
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
    let missing = &ctx.source_history.missing;
    if !missing.is_empty() {
        reasons.push(format!(
            "{} file(s) listed in the card's MHL history are not on the card, e.g. {}",
            missing.len(),
            missing[0]
        ));
    }

    // Destinations that are complete: every file verified, MHL written.
    let mut complete = Vec::new();
    for (d, row) in data.dests.iter().enumerate() {
        let name = format!("destination {} ({})", d + 1, row.root.display());
        if row.state != DestState::Active {
            let what = match row.state {
                DestState::Full => "ran out of space",
                _ => "dropped out",
            };
            reasons.push(match &row.reason {
                Some(r) => format!("{name} {what}: {r}"),
                None => format!("{name} {what}"),
            });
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
        // The journal says written; the drive has the last word.
        if let Some(m) = row.mhl.iter().find(|m| !row.root.join(m).is_file()) {
            reasons.push(format!("{name}: its MHL file {m} is missing"));
            continue;
        }
        complete.push(d);
    }

    // Distinct physical devices, never the source's own.
    let (counted, unknown, device_reasons) =
        count_devices(&complete, source_devices, devices, signed);
    reasons.extend(device_reasons);
    if signed {
        // Name the copies that count only because of the sign-off.
        let (strict, ..) = count_devices(&complete, source_devices, devices, false);
        for d in counted.iter().filter(|d| !strict.contains(d)) {
            on_sign_off.push(format!(
                "destination {} ({})",
                *d + 1,
                data.dests[*d].root.display()
            ));
        }
    }
    if counted.len() < required {
        let mut r = format!(
            "{} verified cop{} on distinct physical devices, {required} needed",
            counted.len(),
            if counted.len() == 1 { "y" } else { "ies" }
        );
        if unknown && !signed {
            r.push_str(
                " (drives that report no identity count as one; sign off with \
                 --unknown-drives-are-separate <initials> if you know they are separate)",
            );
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
        unknown_devices_sign_off: sign_off,
        counted_on_sign_off: on_sign_off,
    }
}
