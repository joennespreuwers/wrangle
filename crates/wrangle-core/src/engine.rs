//! Job orchestration: start, resume, and the copy → verify rounds.

use crate::journal::{
    self, DestRow, DestState, FdState, FileDest, FileRow, JobData, JobOptions, JobPhase, JobRow,
    Journal,
};
use crate::mhl::SourceHistory;
use crate::preflight::{self, PreflightError, Warning};
use crate::scan::{self, Scan};
use crate::speed::Meter;
use crate::{
    copy, safe, verify, DestFile, DestStatus, DestinationResult, DestinationState, Event,
    FileResult, JobError, JobReport, JobSpec, Outcome, RunOptions, Stage, Timings, VerifyMode,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use wrangle_hash::HashAlgo;
use wrangle_io::CacheBypass;

/// At most this many copy → verify rounds. A readback mismatch triggers one
/// re-copy of that file (plan §3.3), which needs a second round.
const MAX_ROUNDS: usize = 3;

pub(crate) enum StopReason {
    Paused(String),
    Cancelled,
}

pub(crate) struct Ctx<'a> {
    pub data: JobData,
    journal: &'a mut Journal,
    pub opts: &'a RunOptions,
    on_event: &'a mut dyn FnMut(&Event),
    pub stop: Option<StopReason>,
    pub bypass: Vec<CacheBypass>,
    pub copy_time: Duration,
    pub verify_time: Duration,
    /// The card's own MHL histories (MHL awareness).
    pub source_history: SourceHistory,
    /// Warnings raised after preflight (MHL, devices).
    pub warnings: Vec<Warning>,
    /// Drives already reported as slow in this run (`None`: the source).
    slow: Vec<Option<usize>>,
}

impl<'a> Ctx<'a> {
    /// Warns, once per drive, when `who` (`None`: the source) is too slow.
    pub fn check_speed(&mut self, stage: Stage, who: Option<usize>, m: &Meter) {
        if self.slow.contains(&who) || who.is_some_and(|d| !self.dest_active(d)) {
            return;
        }
        let Some(s) = m.check() else { return };
        self.slow.push(who);
        let path = match who {
            Some(d) => self.data.dests[d].root.clone(),
            None => self.data.job.source.clone(),
        };
        self.warn(Warning::SlowDrive {
            destination: who,
            path,
            stage,
            bytes_per_sec: s.bytes_per_sec,
            usual_bytes_per_sec: s.usual,
        });
    }

    /// Checks file `idx`'s copy-stream hashes against the card's MHL
    /// history. Returns the problem, if any.
    pub fn check_source_history(&self, idx: usize) -> Option<String> {
        let f = &self.data.files[idx];
        let primary = f.source_hash.as_ref()?;
        let mut digests = vec![primary];
        digests.extend(f.other_hashes.iter());
        self.source_history.check(idx, f.size, &digests)
    }

    pub fn warn(&mut self, w: Warning) {
        self.emit(Event::Warning { warning: w.clone() });
        self.warnings.push(w);
    }

    pub fn id(&self) -> String {
        self.data.job.id.clone()
    }

    pub fn emit(&mut self, e: Event) {
        (self.on_event)(&e);
    }

    pub fn note_bypass(&mut self, b: CacheBypass) {
        if !self.bypass.contains(&b) {
            self.bypass.push(b);
        }
    }

    /// A copy is only as good as the source read it came from: once the
    /// source of file `idx` has failed (unstable read, MHL mismatch, size
    /// drift), no copy of it may stand as `written` or `verified`, even if
    /// its readback matched the (wrong) copy-stream hash.
    pub fn demote_copies(&mut self, idx: usize) -> Result<(), JobError> {
        let Some(reason) = self.data.files[idx].source_error.clone() else {
            return Ok(());
        };
        let mut changed = Vec::new();
        for (d, fd) in self.data.files[idx].dests.iter_mut().enumerate() {
            if matches!(fd.state, FdState::Written | FdState::Verified) {
                fd.state = FdState::Failed;
                fd.error = Some(format!("not trustworthy, the source failed: {reason}"));
                changed.push(d);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        self.save_file(idx, &changed)
    }

    pub fn save_file(&mut self, idx: usize, dests: &[usize]) -> Result<(), JobError> {
        let id = self.id();
        self.journal
            .save_file(&id, idx, &self.data.files[idx], dests)?;
        Ok(())
    }

    pub fn save_dest(&mut self, d: usize) -> Result<(), JobError> {
        let id = self.id();
        self.journal.set_dest(&id, d, &self.data.dests[d])?;
        Ok(())
    }

    pub fn log(&mut self, kind: &str, detail: &str) -> Result<(), JobError> {
        let id = self.id();
        self.journal.log(&id, kind, detail)?;
        Ok(())
    }

    /// Takes a destination out of the job (unplugged, full). Its pending work
    /// stays pending; the other destinations continue.
    pub fn dest_unavailable(
        &mut self,
        d: usize,
        state: DestState,
        reason: String,
    ) -> Result<(), JobError> {
        if self.data.dests[d].state != DestState::Active {
            return Ok(());
        }
        self.data.dests[d].state = state;
        self.data.dests[d].reason = Some(reason.clone());
        self.save_dest(d)?;
        self.log("destination_unavailable", &format!("{d}: {reason}"))?;
        // Live messages name the drive, not only its number.
        let root = self.data.dests[d].root.display().to_string();
        let reason = if reason.contains(&root) {
            reason
        } else {
            format!("{root}: {reason}")
        };
        self.emit(Event::DestinationUnavailable {
            destination: d,
            reason,
        });
        Ok(())
    }

    /// Sets `stop` if a pause or cancel was requested. Returns true if stopping.
    pub fn check_control(&mut self) -> bool {
        if self.stop.is_none() && self.opts.control.stop_requested() {
            self.stop = Some(if self.opts.control.cancelled() {
                StopReason::Cancelled
            } else {
                StopReason::Paused("paused on request".into())
            });
        }
        self.stop.is_some()
    }

    pub fn pause(&mut self, reason: String) {
        if self.stop.is_none() {
            self.stop = Some(StopReason::Paused(reason));
        }
    }

    pub fn source_present(&self) -> bool {
        self.opts.io.is_present(&self.data.job.source)
            && std::fs::read_dir(&self.data.job.source).is_ok()
    }

    pub fn dest_active(&self, d: usize) -> bool {
        self.data.dests[d].state == DestState::Active
    }

    pub fn has_copy_work(&self) -> bool {
        self.data.files.iter().any(|f| {
            f.source_error.is_none()
                && f.dests
                    .iter()
                    .enumerate()
                    .any(|(d, fd)| fd.state == FdState::Pending && self.dest_active(d))
        })
    }
}

/// Everything decided before a job is created: scan, preflight, the card's
/// MHL history and the final hash algorithms. Writes nothing.
pub(crate) struct Prepared {
    pub scan: Scan,
    pub total: u64,
    pub plan: preflight::Plan,
    pub source_history: SourceHistory,
    pub algos: Vec<HashAlgo>,
    pub fingerprint: String,
}

fn prepare(
    spec: &JobSpec,
    journal: &Journal,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&Event),
) -> Result<Prepared, JobError> {
    on_event(&Event::Stage { stage: Stage::Scan });
    let scan = scan::scan_selection(&spec.source, &spec.ignore, &spec.selection)
        .map_err(PreflightError::Scan)?;
    let total: u64 = scan.files.iter().map(|f| f.size).sum();
    on_event(&Event::Scanned {
        files: scan.files.len(),
        bytes: total,
        ignored: scan.ignored.len(),
    });

    on_event(&Event::Stage {
        stage: Stage::Preflight,
    });
    let mut plan = preflight::preflight(spec, &scan, total, &*opts.io)?;

    // MHL awareness: read the card's own histories before anything else.
    let source_history =
        SourceHistory::load(&spec.source, &scan).map_err(PreflightError::SourceHistory)?;
    let mut algos: Vec<HashAlgo> = Vec::new();
    for a in &spec.algos {
        if !algos.contains(a) {
            algos.push(*a);
        }
    }
    if algos.is_empty() {
        algos.push(HashAlgo::Xxh64);
    }
    let mut added = Vec::new();
    for a in source_history.needed_algos() {
        if !algos.contains(&a) {
            algos.push(a);
            added.push(a.name().to_string());
        }
    }
    if spec.legacy_mhl
        && !algos
            .iter()
            .any(|a| wrangle_mhl::legacy::legacy_tag(a.name()).is_some())
    {
        algos.push(HashAlgo::Md5);
    }
    if !source_history.roots.is_empty() {
        plan.warnings.push(Warning::SourceHistory {
            folders: source_history
                .roots
                .iter()
                .map(|r| crate::mhl::show_history(r))
                .collect(),
            added_algos: added,
        });
    }
    if !source_history.missing.is_empty() {
        plan.warnings.push(Warning::MissingFromHistory {
            count: source_history.missing.len(),
            examples: source_history.missing.iter().take(10).cloned().collect(),
        });
    }
    let fingerprint = scan.fingerprint();
    // Human-error guard (plan §1.3): the same card contents offloaded before.
    let earlier = journal.completed_jobs_with_fingerprint(&fingerprint)?;
    if !earlier.is_empty() && !scan.files.is_empty() {
        plan.warnings.push(Warning::AlreadyOffloaded {
            jobs: earlier.iter().map(|j| j.id.clone()).collect(),
        });
    }
    for w in &plan.warnings {
        on_event(&Event::Warning { warning: w.clone() });
    }
    Ok(Prepared {
        scan,
        total,
        plan,
        source_history,
        algos,
        fingerprint,
    })
}

/// What a job would do, without writing anything: scan, preflight (with
/// every refusal and warning), the final destination folders and hashes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Preview {
    pub source: PathBuf,
    /// `<destination>/<subfolder>/<card>` per destination.
    pub roots: Vec<PathBuf>,
    pub files: usize,
    pub bytes: u64,
    pub algos: Vec<HashAlgo>,
    pub warnings: Vec<Warning>,
}

pub fn preview(
    spec: &JobSpec,
    journal: &Journal,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&Event),
) -> Result<Preview, JobError> {
    let p = prepare(spec, journal, opts, on_event)?;
    Ok(Preview {
        source: std::fs::canonicalize(&spec.source).unwrap_or_else(|_| spec.source.clone()),
        roots: p.plan.roots,
        files: p.scan.files.len(),
        bytes: p.total,
        algos: p.algos,
        warnings: p.plan.warnings,
    })
}

/// Starts a new job: scan, preflight, journal it, then copy and verify.
pub fn start(
    spec: &JobSpec,
    journal: &mut Journal,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&Event),
) -> Result<JobReport, JobError> {
    let Prepared {
        scan,
        plan,
        source_history,
        algos,
        fingerprint,
        ..
    } = prepare(spec, journal, opts, on_event)?;
    let _claim = FolderClaim::take(&plan.roots)?;

    let n_dest = plan.roots.len();
    let data = JobData {
        job: JobRow {
            id: opts.job_id.clone().unwrap_or_else(journal::new_job_id),
            created: SystemTime::now(),
            source: std::fs::canonicalize(&spec.source).unwrap_or_else(|_| spec.source.clone()),
            mode: spec.mode,
            algos,
            chunk_size: spec.chunk_size,
            buffers: spec.buffers,
            ignore: spec.ignore.clone(),
            fingerprint,
            phase: JobPhase::Running,
            reason: None,
            options: JobOptions {
                min_copies: spec.min_copies,
                legacy_mhl: spec.legacy_mhl,
                subfolder: spec.subfolder.clone(),
                tokens: spec.tokens.clone(),
                unknown_devices_sign_off: spec.unknown_devices_sign_off.clone(),
                card_name: spec.card_name.clone(),
                report_formats: spec.report_formats.clone(),
                selection: spec.selection.clone(),
            },
        },
        dests: plan
            .roots
            .iter()
            .map(|root| DestRow {
                parent: root.parent().map(Path::to_path_buf).unwrap_or_default(),
                root: root.clone(),
                state: DestState::Active,
                reason: None,
                sync_method: None,
                mhl: Vec::new(),
                devices: Vec::new(),
            })
            .collect(),
        files: scan
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| FileRow {
                rel: f.rel.clone(),
                size: f.size,
                mtime: f.mtime,
                source_hash: None,
                source_verify_hash: None,
                source_error: None,
                other_hashes: Vec::new(),
                dests: (0..n_dest)
                    .map(|d| {
                        // Already on the destination (merge): never written,
                        // only re-hashed. `written` = waiting for that check.
                        let pre = plan.preexisting[d].get(i).copied().unwrap_or(false);
                        FileDest {
                            state: if pre {
                                FdState::Written
                            } else {
                                FdState::Pending
                            },
                            hash: None,
                            error: None,
                            attempts: 0,
                            preexisting: pre,
                        }
                    })
                    .collect(),
            })
            .collect(),
    };
    journal.create_job(&data)?;
    on_event(&Event::Job {
        job_id: data.job.id.clone(),
        resumed: false,
    });

    let mut ctx = Ctx {
        data,
        journal,
        opts,
        on_event,
        stop: None,
        bypass: Vec::new(),
        copy_time: Duration::ZERO,
        verify_time: Duration::ZERO,
        source_history,
        warnings: Vec::new(),
        slow: Vec::new(),
    };

    // Destination roots (new, unless merging into an existing one, as
    // preflight decided) and the full folder tree, including empty folders.
    for d in 0..n_dest {
        let root = ctx.data.dests[d].root.clone();
        let parent = root.parent().map(Path::to_path_buf).unwrap_or_default();
        let merging = !plan.preexisting[d].is_empty();
        let res = std::fs::create_dir_all(&parent)
            .and_then(|_| {
                if merging {
                    std::fs::create_dir_all(&root)
                } else {
                    std::fs::create_dir(&root)
                }
            })
            .and_then(|_| {
                scan.dirs
                    .iter()
                    .try_for_each(|x| std::fs::create_dir_all(root.join(x)))
            });
        if let Err(e) = res {
            ctx.dest_unavailable(d, DestState::Lost, format!("cannot create folders: {e}"))?;
            continue;
        }
        if merging {
            // An earlier run into this folder that stopped mid-write left
            // temp files; this job holds the folder now, so they go.
            remove_temp_files(&mut ctx, d);
        }
        record_devices(&mut ctx, d)?;
    }

    drive(&mut ctx, &scan)?;
    finish(ctx, &scan, plan.warnings)
}

/// The card folders that running jobs write into, in this process (the
/// daemon runs every job). Two jobs must never write into one folder at the
/// same time: one would take the other's files for its own.
static IN_USE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Holds card folders for one running job; released on drop.
pub(crate) struct FolderClaim(Vec<PathBuf>);

impl FolderClaim {
    pub(crate) fn take(roots: &[PathBuf]) -> Result<FolderClaim, PreflightError> {
        let mut held = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = roots.iter().find(|r| held.contains(r)) {
            return Err(PreflightError::InUse(r.clone()));
        }
        held.extend(roots.iter().cloned());
        Ok(FolderClaim(roots.to_vec()))
    }
}

impl Drop for FolderClaim {
    fn drop(&mut self) {
        let mut held = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        for r in &self.0 {
            if let Some(i) = held.iter().position(|x| x == r) {
                held.swap_remove(i);
            }
        }
    }
}

/// Where the card or a destination drive of a job is mounted now, when that
/// is not where it was when the job ran (a card that came back as
/// `NO NAME 1`, a drive in another dock). Used by [`resume_moved`].
#[derive(Debug, Clone, Default)]
pub struct Moved {
    /// The card's new mount path.
    pub source: Option<PathBuf>,
    /// `(destination index, new parent folder)`: the folder that holds the
    /// card folder, as given to `offload -d`. The card folder keeps its name.
    pub dests: Vec<(usize, PathBuf)>,
}

/// Resumes a paused, interrupted or partial job from its journal.
pub fn resume(
    job_id: &str,
    journal: &mut Journal,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&Event),
) -> Result<JobReport, JobError> {
    resume_moved(job_id, journal, opts, &Moved::default(), on_event)
}

/// [`resume`] for a job whose card or drives are now at other paths. The
/// card must still be the same card (same files, same sizes); copies already
/// on a moved drive are read again before they count, like on any resume.
pub fn resume_moved(
    job_id: &str,
    journal: &mut Journal,
    opts: &RunOptions,
    moved: &Moved,
    on_event: &mut dyn FnMut(&Event),
) -> Result<JobReport, JobError> {
    let mut data = journal
        .load(job_id)?
        .ok_or_else(|| JobError::NotFound(job_id.to_string()))?;
    if let Some(why) = data.why_not_resumable() {
        return Err(JobError::CannotResume(why));
    }
    if let Some(src) = &moved.source {
        // The card keeps the name it had: its folders and reports are named
        // after it, not after the path it came back at (`NO NAME 1`).
        if data.job.options.card_name.is_none() {
            data.job.options.card_name = data
                .job
                .source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
        }
        data.job.source = std::fs::canonicalize(src).map_err(|e| {
            JobError::CannotResume(format!("source {} is not available ({e})", src.display()))
        })?;
    }
    for (d, parent) in &moved.dests {
        let n = data.dests.len();
        let row = data.dests.get_mut(*d).ok_or_else(|| {
            JobError::CannotResume(format!(
                "the job has {n} destination(s); there is no destination {}",
                d + 1
            ))
        })?;
        let parent = std::fs::canonicalize(parent).map_err(|e| {
            JobError::CannotResume(format!("{} is not available ({e})", parent.display()))
        })?;
        let name = row
            .root
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        row.root = parent.join(name);
        row.parent = parent;
    }
    let roots: Vec<PathBuf> = data.dests.iter().map(|d| d.root.clone()).collect();
    let _claim = FolderClaim::take(&roots)?;

    on_event(&Event::Stage { stage: Stage::Scan });
    let scan = scan::scan_selection(
        &data.job.source,
        &data.job.ignore,
        &data.job.options.selection,
    )
    .map_err(|e| {
        JobError::CannotResume(format!(
            "source {} is not available ({e}); re-insert the card, or if it is mounted \
             at another path now, resume with --source <path>",
            data.job.source.display()
        ))
    })?;
    if scan.fingerprint() != data.job.fingerprint {
        return Err(JobError::CannotResume(format!(
            "{} is not the card this job copied: its files changed since the job started. \
             Insert that card to resume, or start a new offload for this one",
            data.job.source.display()
        )));
    }
    // Same card: keep the new paths.
    if moved.source.is_some() {
        journal.set_source(&data.job.id, &data.job.source)?;
        journal.set_options(&data.job.id, &data.job.options)?;
    }
    for (d, _) in &moved.dests {
        let r = &data.dests[*d];
        journal.move_dest(&data.job.id, *d, &r.parent, &r.root)?;
    }
    let total: u64 = scan.files.iter().map(|f| f.size).sum();
    on_event(&Event::Scanned {
        files: scan.files.len(),
        bytes: total,
        ignored: scan.ignored.len(),
    });
    let source_history =
        SourceHistory::load(&data.job.source, &scan).map_err(JobError::CannotResume)?;
    on_event(&Event::Job {
        job_id: data.job.id.clone(),
        resumed: true,
    });

    let mut ctx = Ctx {
        data,
        journal,
        opts,
        on_event,
        stop: None,
        bypass: Vec::new(),
        copy_time: Duration::ZERO,
        verify_time: Duration::ZERO,
        source_history,
        warnings: Vec::new(),
        slow: Vec::new(),
    };
    ctx.log("resume", "")?;

    for d in 0..ctx.data.dests.len() {
        let root = ctx.data.dests[d].root.clone();
        // The drive is there but the card folder isn't: the job stopped
        // before creating it (or someone removed it). Create it and copy.
        let parent = &ctx.data.dests[d].parent;
        if !ctx.opts.io.is_present(&root)
            && ctx.opts.io.is_present(parent)
            && root.symlink_metadata().is_err()
        {
            let _ = std::fs::create_dir(&root);
        }
        if !ctx.opts.io.is_present(&root) {
            let reason = format!(
                "{} is not connected; if the drive is mounted at another path now, \
                 resume with --dest {}=<path>",
                root.display(),
                d + 1
            );
            if ctx.data.dests[d].state == DestState::Active {
                ctx.dest_unavailable(d, DestState::Lost, reason)?;
            } else {
                ctx.emit(Event::DestinationUnavailable {
                    destination: d,
                    reason,
                });
            }
            continue;
        }
        if ctx.data.dests[d].state != DestState::Active {
            ctx.data.dests[d].state = DestState::Active;
            ctx.data.dests[d].reason = None;
            ctx.save_dest(d)?;
        }
        for x in &scan.dirs {
            let _ = std::fs::create_dir_all(root.join(x));
        }
        remove_temp_files(&mut ctx, d);
        reconcile_dest(&mut ctx, d)?;
        // The drive at this path now: it may not be the one of the first run.
        record_devices(&mut ctx, d)?;
    }

    drive(&mut ctx, &scan)?;
    finish(ctx, &scan, Vec::new())
}

/// Stores which physical devices a destination is on, for the catalogue.
fn record_devices(ctx: &mut Ctx, d: usize) -> Result<(), JobError> {
    let root = ctx.data.dests[d].root.clone();
    if let Ok(set) = ctx.opts.io.devices(&root) {
        ctx.data.dests[d].devices = set.iter().map(device_label).collect();
        ctx.save_dest(d)?;
    }
    Ok(())
}

pub(crate) fn device_label(d: &wrangle_io::PhysicalDevice) -> String {
    match d {
        wrangle_io::PhysicalDevice::Disk {
            id,
            bsd_or_kernel_name,
            ..
        } => format!("{id} ({bsd_or_kernel_name})"),
        wrangle_io::PhysicalDevice::Network { server, share } => format!("//{server}/{share}"),
        wrangle_io::PhysicalDevice::Unknown { hint } => format!("unknown ({hint})"),
        wrangle_io::PhysicalDevice::VirtualDisk { hint } => format!("virtual ({hint})"),
    }
}

/// Brings one destination's journal state in line with what is on disk now.
///
/// Nothing the journal says about the destination is trusted across a stop:
/// the drive at this path may be another one (shuttles and card folders
/// share names), and files may have changed. So:
/// - `verified` copies are read and checked again before they count, and
///   left alone if they no longer match;
/// - a file at a `pending`/`writing` path is never deleted: it may be ours
///   (renamed just before a crash) or not. It is checked against the card
///   like a file that was there at the start of a merge, and left alone if
///   it differs;
/// - write errors are retried.
fn reconcile_dest(ctx: &mut Ctx, d: usize) -> Result<(), JobError> {
    let root = ctx.data.dests[d].root.clone();
    let mut recheck = false;
    for i in 0..ctx.data.files.len() {
        let final_path = root.join(&ctx.data.files[i].rel);
        let exists = final_path.symlink_metadata().is_ok();
        let fd = &mut ctx.data.files[i].dests[d];
        if exists && fd.state == FdState::Verified {
            // Checked like a file that was there before: if it no longer
            // matches, it is reported and left alone, never replaced (on a
            // swapped drive it is someone else's file).
            fd.state = FdState::Written;
            fd.preexisting = true;
            fd.hash = None;
            recheck = true;
            ctx.save_file(i, &[d])?;
            continue;
        }
        if fd.preexisting {
            // Gone since the job started (or moved away after it failed as
            // a different file): copy it like any other file.
            if !exists
                && matches!(
                    fd.state,
                    FdState::Written | FdState::Verified | FdState::Failed
                )
            {
                fd.error = None;
                fd.state = FdState::Pending;
                fd.hash = None;
                fd.preexisting = false;
                ctx.save_file(i, &[d])?;
            }
            continue;
        }
        let changed = match fd.state {
            // Not ours as far as the journal knows: check it, never delete it.
            FdState::Writing | FdState::Pending if exists => {
                fd.state = FdState::Written;
                fd.preexisting = true;
                fd.hash = None;
                fd.error = None;
                true
            }
            // A write error (not a different file at the destination: those
            // are `preexisting`): try again.
            FdState::Failed if !exists => {
                fd.state = FdState::Pending;
                fd.error = None;
                fd.attempts = 0;
                true
            }
            FdState::Writing => {
                fd.state = FdState::Pending;
                true
            }
            // Journal says written, but the file is gone (rename not durable,
            // or removed by someone): copy again.
            FdState::Written | FdState::Verified if !exists => {
                fd.state = FdState::Pending;
                fd.hash = None;
                true
            }
            _ => false,
        };
        if changed {
            ctx.save_file(i, &[d])?;
        }
    }
    // The MHL describes files that are checked again: write it again once
    // they pass, so the history matches what is on the drive now.
    if recheck && !ctx.data.dests[d].mhl.is_empty() {
        ctx.data.dests[d].mhl.clear();
        ctx.save_dest(d)?;
    }
    Ok(())
}

/// Deletes this job's leftover temp files (`.<hash>.wrangle-part`) on one
/// destination. Temp files of other jobs writing into the same folder are
/// left alone.
fn remove_temp_files(ctx: &mut Ctx, d: usize) {
    let root = ctx.data.dests[d].root.clone();
    for f in &ctx.data.files {
        if matches!(f.dests[d].state, FdState::Pending | FdState::Writing) {
            let _ = std::fs::remove_file(crate::copy::temp_name(&root.join(&f.rel)));
        }
    }
}

fn drive(ctx: &mut Ctx, scan: &Scan) -> Result<(), JobError> {
    let id = ctx.id();
    ctx.journal.set_phase(&id, JobPhase::Running, None)?;

    for _round in 0..MAX_ROUNDS {
        ctx.emit(Event::Stage { stage: Stage::Copy });
        copy::copy_pass(ctx, &scan.dirs)?;
        if ctx.stop.is_some() {
            break;
        }
        if ctx.data.job.mode != VerifyMode::Inline {
            ctx.emit(Event::Stage {
                stage: Stage::Verify,
            });
            verify::verify_pass(ctx)?;
            if ctx.stop.is_some() {
                break;
            }
        }
        if !ctx.has_copy_work() {
            break;
        }
    }
    verify::flag_all_destination_mismatches(ctx)?;
    for i in 0..ctx.data.files.len() {
        ctx.demote_copies(i)?;
    }
    if ctx.stop.is_none() && ctx.data.job.mode != VerifyMode::Inline {
        write_mhls(ctx)?;
    }

    let (phase, reason) = match &ctx.stop {
        Some(StopReason::Paused(r)) => (JobPhase::Paused, Some(r.clone())),
        Some(StopReason::Cancelled) => (
            JobPhase::Cancelled,
            Some("cancelled on request".to_string()),
        ),
        None => (JobPhase::Completed, None),
    };
    if let Some(r) = &reason {
        ctx.emit(Event::Paused { reason: r.clone() });
    }
    ctx.data.job.phase = phase;
    ctx.data.job.reason = reason.clone();
    ctx.journal.set_phase(&id, phase, reason.as_deref())?;
    ctx.emit(Event::Stage { stage: Stage::Done });
    Ok(())
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn show_rel(r: &Path) -> String {
    if r.as_os_str().is_empty() {
        ".".to_string()
    } else {
        r.to_string_lossy().replace('\\', "/")
    }
}

/// Writes the MHL files on every complete destination that has none yet.
fn write_mhls(ctx: &mut Ctx) -> Result<(), JobError> {
    for d in 0..ctx.data.dests.len() {
        let complete = ctx.dest_active(d)
            && ctx.data.dests[d].mhl.is_empty()
            && ctx
                .data
                .files
                .iter()
                .all(|f| f.dests[d].state == FdState::Verified && f.source_error.is_none());
        if !complete {
            continue;
        }
        match crate::mhl::write_destination(ctx, d) {
            Ok(files) => {
                ctx.log("mhl", &format!("{d}: {}", files.join(", ")))?;
                ctx.data.dests[d].mhl = files;
                ctx.save_dest(d)?;
            }
            Err(reason) => {
                ctx.log("mhl_failed", &format!("{d}: {reason}"))?;
                ctx.warn(Warning::MhlNotWritten {
                    destination: d,
                    reason,
                });
            }
        }
    }
    Ok(())
}

/// Builds the report of this run and stores it in the journal, so clients
/// can fetch it later (`job.get`) without re-running anything.
fn finish(ctx: Ctx, scan: &Scan, warnings: Vec<Warning>) -> Result<JobReport, JobError> {
    let r = report(&ctx, scan, warnings);
    ctx.journal.save_report(&r)?;
    Ok(r)
}

fn report(ctx: &Ctx, scan: &Scan, mut warnings: Vec<Warning>) -> JobReport {
    warnings.extend(ctx.warnings.iter().cloned());
    let data = &ctx.data;
    let io = &ctx.opts.io;
    let source_devices = io.devices(&data.job.source).ok();
    let devices: Vec<Option<wrangle_io::DeviceSet>> = data
        .dests
        .iter()
        .map(|d| io.devices(&d.root).ok())
        .collect();
    let unchanged = match scan::scan_selection(
        &data.job.source,
        &data.job.ignore,
        &data.job.options.selection,
    ) {
        Ok(now) if now.fingerprint() == data.job.fingerprint => Ok(()),
        Ok(_) => Err("the source changed since it was scanned".to_string()),
        Err(e) => Err(format!("the source can no longer be read: {e}")),
    };
    let safe_to_format = safe::evaluate(ctx, source_devices.as_ref(), &devices, unchanged);
    let mode = data.job.mode;
    let files: Vec<FileResult> = data
        .files
        .iter()
        .map(|f| FileResult {
            path: f.rel.to_string_lossy().into_owned(),
            size: f.size,
            source_hash: f.source_hash.clone(),
            source_verify_hash: f.source_verify_hash.clone(),
            other_hashes: f.other_hashes.clone(),
            source_error: f.source_error.clone(),
            destinations: f
                .dests
                .iter()
                .map(|fd| DestFile {
                    status: match fd.state {
                        FdState::Pending | FdState::Writing => DestStatus::Pending,
                        FdState::Written => DestStatus::Copied,
                        FdState::Verified => DestStatus::Verified,
                        FdState::Failed => DestStatus::Failed(fd.error.clone().unwrap_or_default()),
                    },
                    hash: fd.hash.clone(),
                    already_present: fd.preexisting,
                })
                .collect(),
        })
        .collect();

    let destinations = data
        .dests
        .iter()
        .enumerate()
        .map(|(d, row)| DestinationResult {
            root: row.root.clone(),
            state: match row.state {
                DestState::Active => DestinationState::Active,
                DestState::Lost => DestinationState::Lost,
                DestState::Full => DestinationState::Full,
            },
            reason: row.reason.clone(),
            sync_method: row.sync_method,
            mhl: row.mhl.clone(),
            devices: devices[d]
                .as_ref()
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default(),
            bytes_written: data
                .files
                .iter()
                .filter(|f| matches!(f.dests[d].state, FdState::Written | FdState::Verified))
                .map(|f| f.size)
                .sum(),
            verified_files: data
                .files
                .iter()
                .filter(|f| f.dests[d].state == FdState::Verified)
                .count(),
            failed_files: data
                .files
                .iter()
                .filter(|f| f.dests[d].state == FdState::Failed)
                .count(),
        })
        .collect();

    let any_failed = data
        .files
        .iter()
        .any(|f| f.source_error.is_some() || f.dests.iter().any(|fd| fd.state == FdState::Failed));
    let good = if mode == VerifyMode::Inline {
        FdState::Written
    } else {
        FdState::Verified
    };
    let all_good = data.files.iter().all(|f| {
        f.dests.iter().all(|fd| fd.state == good)
            && (mode != VerifyMode::SourceDest || f.source_verify_hash.is_some())
    });
    let outcome = match (&ctx.stop, any_failed, all_good) {
        (Some(StopReason::Cancelled), _, _) => Outcome::Cancelled,
        (_, true, _) => Outcome::Failed,
        (Some(StopReason::Paused(_)), _, _) => Outcome::Paused,
        (None, false, true) if mode == VerifyMode::Inline => Outcome::CopiedUnverified,
        (None, false, true) => Outcome::Verified,
        (None, false, false) => Outcome::Partial,
    };

    let lossy = |p: &PathBuf| p.to_string_lossy().into_owned();
    JobReport {
        job_id: data.job.id.clone(),
        wrangle_version: env!("CARGO_PKG_VERSION").to_string(),
        source: data.job.source.clone(),
        card_name: data.job.options.card_name.clone(),
        selection: data
            .job
            .options
            .selection
            .iter()
            .map(|p| show_rel(p))
            .collect(),
        mode,
        algos: data.job.algos.clone(),
        outcome,
        safe_to_format,
        source_histories: ctx
            .source_history
            .roots
            .iter()
            .map(|r| show_rel(r))
            .collect(),
        created_unix: unix(data.job.created),
        finished_unix: unix(SystemTime::now()),
        tokens: data.job.options.tokens.clone(),
        reason: data.job.reason.clone(),
        total_bytes: data.files.iter().map(|f| f.size).sum(),
        files,
        destinations,
        ignored: scan.ignored.iter().map(lossy).collect(),
        symlinks: scan.symlinks.iter().map(lossy).collect(),
        warnings,
        cache_bypass: ctx.bypass.clone(),
        timings: Timings {
            copy: ctx.copy_time,
            verify: ctx.verify_time,
        },
    }
}
