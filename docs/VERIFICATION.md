# How Wrangle verifies a copy

This page describes exactly what Wrangle does before it calls a file
"verified", and a card "SAFE TO FORMAT". If the code and this page disagree,
that is a data-integrity bug.

Status: **Phase 1 (0.1.0)**. Covers the copy, verify, journal and resume
stages, ASC MHL, and the SAFE TO FORMAT rule.

## 1. Copy: read once, write N times

1. The source file is opened **read-only** with the page cache bypassed (§4).
   Wrangle never opens anything on the source for writing.
2. The file is read in aligned chunks (default 8 MiB). Each chunk is handed to
   every destination writer and to the hasher. The hasher computes every
   requested algorithm from the same stream (one thread per algorithm). The
   first algorithm's result is `H_src`, used for verification. The others are
   recorded in the MHL and the report.
3. Each destination writes to a temporary name, `.<name>.wrangle-part`, created
   exclusively (fails if anything exists there).
4. After the last byte, Wrangle checks two things:
   - The number of bytes read equals the size recorded at scan time. A reader
     that reports end-of-file early is treated as a read error and retried.
   - The source file is stat'ed again. If its size or mtime changed, the file
     is FAILED ("source modified during copy") and every temp file is deleted.
5. Each destination sets the mtime, then **flushes to stable storage**:
   - macOS: `fcntl(F_FULLFSYNC)`, which also flushes the drive's own write
     cache. Plain `fsync` on macOS does not. If the filesystem refuses
     `F_FULLFSYNC` (some SMB/FUSE), Wrangle falls back to `fsync` and the
     report says so.
   - Linux: `fsync`.
   - Windows: `FlushFileBuffers`.
6. The temp file is renamed to its final name with a **no-replace** rename
   (`renamex_np(RENAME_EXCL)` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux,
   `MoveFileExW` without `REPLACE_EXISTING` on Windows). An existing file is
   never overwritten. A file under its final name is always complete and
   flushed.
7. After all files, every folder that was written into is flushed (macOS,
   Linux), so the renames are durable.

### Source read errors

A read error is retried up to **3 times** with backoff (0.5 s, 1 s). After
that the file is FAILED, the job continues with the other files, and the card
is never "safe". If the whole source disappears (card pulled), the job
**pauses** instead: re-insert the card and `wrangle resume <job>`.

## 2. Verify

| Mode | Reads | A file is verified when |
|---|---|---|
| `dest` | every destination file, uncached | `H_dst[i] == H_src` for every destination |
| `source+dest` (default) | `dest` + a second, independent, uncached read of the source | additionally `H_src2 == H_src` |
| `inline` | none | never: reported as "copied, not verified" |

- Destinations and the source are read **in parallel**, one thread each.
- A destination mismatch or read error deletes that copy (it was written by
  this job) and **re-copies it once**. A second failure is FAILED with
  "suspect the destination drive, cable or port".
- A mismatch on **every** destination for the same file is flagged as a
  likely source-read or host-RAM problem.
- A source mismatch (`H_src2 != H_src`) fails the file as "source read is
  unstable". Wrangle never picks a "winning" read.
- **A copy is only as good as the source read it came from.** When a file's
  source fails for any reason (unstable read, MHL mismatch, read error), every
  copy of it is marked FAILED ("not trustworthy, the source failed"), even if
  its readback matched the copy-stream hash. The report, the catalogue and the
  MHL never show such a copy as verified.
- mtimes, sizes and names are never used as evidence of a good copy. Only
  hashes are.

### Existing destination folders

If `<destination>/<path>/<card>` already exists, the policy decides
(`--existing`, or `existing` in a preset):

- **merge** (default): copy into it.
  - A file already at its final name is **not trusted**: it is never written,
    never deleted, and counts as verified only when an uncached re-hash
    equals `H_src` (the source is still read and hashed as normal).
  - If it differs, that copy is FAILED ("a different file … was left
    untouched"). Wrangle never re-copies over it. Move it away and resume.
  - Only files that are missing are copied. The free-space check counts only
    those.
  - Preflight refuses when the destination has a folder where the card has a
    file, or the reverse.
  - The MHL history on the destination is continued: a new generation, with
    every file listed.
- **suffix**: copy into `<card>_2` (or the next free number).
- **fail**: refuse the job.

Limit: a card that carries its own ASC MHL history can't be merged into a
destination whose copy of that history was extended by an earlier offload.
The destination's `ascmhl_chain.xml` then differs from the card's, so that
file fails. Use `--existing suffix` for such re-offloads.

## 3. ASC MHL and the source's own history

- **Before copying**, Wrangle looks for an `ascmhl/` history on the source
  (camera, or an earlier offload). Every format it recorded is added to the
  job's algorithms. Each file's copy-stream hash must match every recorded
  hash and size. A mismatch is a **hard stop** for that file. This is the
  only defence against a reader that returns the *same* wrong bytes on every
  read (§6).
- **After verification**, each destination on which every file verified gets
  a new ASC MHL generation (`transfer`). Any history copied from the card is
  continued, and nested histories are referenced. The creator comment records
  the verification mode. `--legacy-mhl` also writes an MHL 1.1 file.
- `wrangle verify <folder>` re-reads a destination uncached, months later, and
  checks it against its MHL history. Histories written by Wrangle pass the
  reference `ascmhl` tool, and Wrangle verifies histories written by `ascmhl`
  (CI: `mhl-interop.yml`).

## 4. Reading the media, not RAM

If you read a file back straight after writing it, the OS serves it from the
page cache and the "verification" proves nothing. Every verification read, and
every source read, bypasses the cache:

| OS | Method | Notes |
|---|---|---|
| macOS | `F_NOCACHE` on the reader **and** the writer, `F_RDAHEAD` off, and before every read, cached pages are evicted with `msync(MS_INVALIDATE)` on a shared mapping | `F_NOCACHE` alone does **not** evict pages that are already cached. Wrangle's own test proved this: with the eviction step removed, a file whose pages were cached returned stale bytes after the media had been changed. |
| Linux | `O_DIRECT` with 4 KiB-aligned buffers, offsets and lengths | If the filesystem refuses `O_DIRECT` (tmpfs, some FUSE), the fallback is `posix_fadvise(DONTNEED)` before reading. This is weaker and is reported as `fadvise_fallback`. |
| Windows | `FILE_FLAG_NO_BUFFERING` with sector-aligned I/O | Not covered by the automated cache-bypass test (see below). |

The report lists the method used (`cache_bypass`).

### The test that proves it

`crates/wrangle-io/tests/cache_bypass.rs` (run with `WRANGLE_CACHE_TEST=1`;
CI runs it on macOS and Linux):

1. Create and mount a small disk image (macOS `hdiutil`, Linux loop device).
2. Write a file with Wrangle's writer and flush it.
3. *Warm variant:* read the file normally, so its pages sit in the page cache.
4. Flip a byte of the file **directly on the raw device**, behind the
   filesystem and its cache.
5. Read with Wrangle's uncached reader. The test **fails** if it returns the
   original bytes.

In the warm variant a normal read still returns the original bytes, which
confirms the test really exercises the cache.

**Windows:** the same test can't be built soundly. Windows refuses raw writes
to sectors inside a mounted volume. The only way to allow them is to lock or
dismount the volume, and that purges the volume's cache, so the test would
pass whether or not the bypass works. With `FILE_FLAG_NO_BUFFERING`, NTFS
flushes and purges any cached pages of the range before the read, by
contract. A sound test needs a second host (SMB) or a virtual disk whose
backing file can be modified while it is attached. Both are planned for the
hardware test rig (plan §8.7).

## 5. Journal, resume and SAFE TO FORMAT

- Every state change is committed to a SQLite journal (WAL,
  `synchronous=FULL`) **before** the next step starts. The journal lives in
  the user data folder (`WRANGLE_HOME` overrides it).
- Each file has a state per destination: `pending → writing → written →
  verified | failed`.
- `wrangle resume <job>` re-scans the card and **refuses** if its
  fingerprint (sorted paths, sizes, mtimes) changed. It then:
  - deletes `.wrangle-part` leftovers;
  - re-copies `writing` files and `written` files that are missing;
  - re-verifies `written` files;
  - skips `verified` files.
- A destination that is unplugged mid-job becomes `lost`, and one that is full
  becomes `full`. The others continue; the job is `partial` (exit code 2).
  Resume picks the destination up again once it is back.

**SAFE TO FORMAT** is shown only when **all** of these hold:

- at least N verified copies (default 2, `--copies`) in `dest` or
  `source+dest` mode;
- on N **distinct physical devices**. Two folders on one drive, or two
  volumes in one APFS container, count once. A copy on the card's own device
  does not count.
- A mounted disk image (`.dmg`, `.sparsebundle`, a Linux loop device) counts
  as the drive that holds its file. When that drive can't be found, the image
  counts as the same device as every other copy: it could be a file on any of
  them. That is always so for a mounted VHD on Windows. A RAM disk is treated
  the same way.
- Drives that report no identity (some USB bridges, RAID enclosures) count
  as one device. The exception is when someone signs off with their initials
  that they are separate (`--unknown-drives-are-separate JS`). The sign-off is
  stored in the journal, and the report names every copy that counted only
  because of it. It never overrides a drive that *was* identified as shared,
  and it never overrides a failure.
- every file verified on each counted copy, and zero failures anywhere;
- an MHL generation written on each counted copy;
- the card re-scanned at the end with an unchanged fingerprint.

Otherwise the verdict is **NOT SAFE**, with every reason that applies.

| Exit code | Meaning |
|---|---|
| 0 | verified (or copied, in `inline` mode) |
| 1 | usage or setup error |
| 2 | partial: a destination is lost or full; resume to finish |
| 3 | at least one file failed |
| 4 | preflight refused the job |
| 5 | paused or cancelled; resume to finish |

## 6. The fault-injection suite (release gate)

`crates/wrangle-core/tests/faults.rs` runs the real engine on top of an
in-process fault-injecting volume. That volume can inject:

- bit flips on read and on write;
- short reads (legal), and a reader that reports end-of-file early;
- writes that are silently dropped while reporting success;
- EIO at a given offset;
- ENOSPC after a given number of bytes;
- a device that vanishes mid-file, and comes back for the resume.

Each failure case of plan §5 has a scenario. After **every** run, the
suite checks this invariant:

- every copy reported verified is byte-identical to the source;
- "verified" means every file verified on every destination;
- SAFE TO FORMAT implies verified, with enough distinct copies;
- an MHL exists only where every file verified, and it re-verifies from disk;
- a finished job leaves no temp files.

A seeded random sweep throws mixed faults at the engine and checks the
invariant alone. It runs 40 seeds in CI; set `WRANGLE_FAULT_SEEDS` for more.
The suite found two bugs before 0.1.0, both fixed:

- a reader reporting end-of-file early produced a short copy that "verified"
  against its own short hash;
- copies of a file whose source read was unstable kept a per-copy "verified"
  status, although the job failed.

No release ships while any of these tests, the cache-bypass tests or the MHL
interop tests fail (plan §8).

## 7. Known limits (stated honestly)

- **A consistently wrong source read** is undetectable without a reference.
  A reader that returns the *same* wrong bytes on every read produces
  matching copies and matching re-reads. Only a hash recorded earlier (a
  camera or earlier offload MHL on the card) catches it. In `dest` mode, even
  a one-off bad source read goes unnoticed, which is why `source+dest` is the
  default.
- **Drive-internal caches:** a full flush is the most software can ask for. A
  drive or enclosure that lies about flushing can still lose data on power
  loss.
- **Network destinations (SMB/NFS):** an uncached client read can still be
  served from the *server's* cache. Such copies are "verified as served by
  the NAS".
- **Hardware RAID / enclosures** present one logical device. Wrangle cannot
  see the disks behind them, so they count as one device for SAFE TO FORMAT.
- **Not yet in Phase 1:** FUSE-level fault injection and Linux device-mapper
  tests (plan §8.1–8.2), the Windows cache-bypass test, and the manual hardware
  checklist and soak test (plan §8.7–8.8).
