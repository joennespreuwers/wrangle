# How Wrangle verifies a copy

This page describes exactly what Wrangle does before it calls a file
"verified". If the code and this page disagree, that is a data-integrity bug.

Status: **Phase 0**. Covers the copy and verify stages only. ASC MHL, the
journal, and the SAFE TO FORMAT rule are not implemented yet (see `plan.md`).

## 1. Copy: read once, write N times

1. The source file is opened **read-only** with the page cache bypassed (§3).
   Wrangle never opens anything on the source for writing.
2. The file is read in aligned chunks (default 8 MiB). Each chunk is handed to
   every destination writer and to the hasher. The hash of this stream is
   `H_src`.
3. Each destination writes to a temporary name, `.<name>.wrangle-part`, created
   exclusively (fails if anything exists there).
4. After the last byte, the source file is stat'ed again. If its size or mtime
   changed, the file is FAILED ("source modified during copy") and every temp
   file is deleted.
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

## 2. Verify

| Mode | Reads | A file is verified when |
|---|---|---|
| `dest` | every destination file, uncached | `H_dst[i] == H_src` for every destination |
| `source+dest` (default) | `dest` + a second, independent, uncached read of the source | additionally `H_src2 == H_src` |
| `inline` | none | never: reported as "copied, not verified" |

- Destinations and the source are read **in parallel**, one thread each.
- A destination mismatch fails that file on that destination. (Phase 0 does
  not re-copy automatically yet.)
- A mismatch on **every** destination for the same file is flagged as a
  likely source-read or host-RAM problem.
- A source mismatch (`H_src2 != H_src`) fails the file as "source read is
  unstable". Wrangle never picks a "winning" read.
- mtimes, sizes and names are never used as evidence of a good copy. Only
  hashes are.

## 3. Reading the media, not RAM

If you read a file back straight after writing it, the OS serves it from the
page cache and the "verification" proves nothing. Every verification read, and
every source read, bypasses the cache:

| OS | Method | Notes |
|---|---|---|
| macOS | `F_NOCACHE` on the reader **and** the writer, `F_RDAHEAD` off, and before every read, cached pages are evicted with `msync(MS_INVALIDATE)` on a shared mapping | `F_NOCACHE` alone does **not** evict pages that are already cached. Wrangle's own test proved this: with the eviction step removed, a file whose pages were cached returned stale bytes after the media had been changed. |
| Linux | `O_DIRECT` with 4 KiB-aligned buffers, offsets and lengths | If the filesystem refuses `O_DIRECT` (tmpfs, some FUSE), the fallback is `posix_fadvise(DONTNEED)` before reading. This is weaker and is reported as `fadvise_fallback`. |
| Windows | `FILE_FLAG_NO_BUFFERING` with sector-aligned I/O | Not yet covered by the automated cache-bypass test. |

The report lists the method used (`cache_bypass`).

### The test that proves it

`crates/wrangle-io/tests/cache_bypass.rs` (run with `WRANGLE_CACHE_TEST=1`):

1. Create and mount a small disk image (macOS `hdiutil`, Linux loop device).
2. Write a file with Wrangle's writer and flush it.
3. *Warm variant:* read the file normally, so its pages sit in the page cache.
4. Flip a byte of the file **directly on the raw device**, behind the
   filesystem and its cache.
5. Read with Wrangle's uncached reader. The test **fails** if it returns the
   original bytes.

In the warm variant a normal read still returns the original bytes, which
confirms the test really exercises the cache.

## 4. Known limits (stated honestly)

- **Drive-internal caches:** a full flush is the most software can ask for. A
  drive or enclosure that lies about flushing can still lose data on power
  loss.
- **Network destinations (SMB/NFS):** an uncached client read can still be
  served from the *server's* cache. Such copies are "verified as served by
  the NAS".
- **Hardware RAID / enclosures** present one logical device; Wrangle cannot
  see the disks behind them.
- **Phase 0 gaps:** no read retries, no automatic re-copy on mismatch, no
  crash-safe journal, no MHL, no SAFE TO FORMAT status. See `plan.md` §10.
