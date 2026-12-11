# Wrangle: an open-source DIT offload tool

> **Name: Wrangle.** App "Wrangle", CLI `wrangle`, daemon `wrangled`, Rust crates `wrangle-*` (`wrangle` is free on crates.io). Named after the on-set data wrangler role. Note: one letter away from Cloudflare's `wrangler` CLI; check GitHub org + domain availability before the first public release.
> Goal: a free, open-source, cross-platform replacement for Hedge OffShoot and ShotPut Pro. It must be safe enough to format camera cards on, on a paid shoot.

---

## 0. Why this should exist

- The professional offload tools are all closed and paid: Hedge OffShoot, ShotPut Pro, Silverstack, OWC Copy That, YoYotta.
- I found only two open-source projects in this space:
  - `thejoltjoker/offload`, a simple photo-card offloader. It doesn't do multi-destination DIT work.
  - `ascmhl`, the ASC reference implementation (Python, MIT). It creates and verifies MHL histories. It doesn't copy.
- Nothing open does **multi-destination verified offloads + ASC MHL + reports + card-safety tracking**. That gap is the project.
- A secondary goal is to be **transparent where the commercial tools are not**:
  - Publish the exact verification algorithm.
  - Publish a reproducible benchmark method.
  - Make every verification step visible in the logs.

**What "done" means:** a DIT can mount a card, press one button, and get two or more bit-verified copies on separate physical drives. They also get an ASC MHL generation on every destination, a PDF/CSV/JSON report, a clear "SAFE TO FORMAT" status, and a job that survives a yanked cable or a power cut without lying about its state.

---

## 1. Feature scope

Legend: **M** = MVP (CLI, usable on set), **1** = v1.0 (GUI, feature parity), **L** = later.

### 1.1 Core copy and verification

| Feature | Hedge | ShotPut | Wrangle | Phase |
|---|---|---|---|---|
| Multi-destination, single source read | ✓ | ✓ | ✓ | M |
| Multiple sources in one job / queue | ✓ | ✓ | ✓ | M |
| Destination verification (uncached readback) | ✓ | ✓ | ✓ | M |
| Source verification (2nd independent source read) | ✓ | ? | ✓ | M |
| Verification modes + auto-switch by source name | ✓ | – | ✓ | 1 |
| Cascading (fast drives first, slow drives fed from a verified copy) | ✓ (Pro) | – | ✓ | 1 |
| Stop / pause / resume, crash-safe | ✓ | ✓ | ✓ | M |
| Duplicate detection (skip identical files already at destination; "identical" = uncached re-hash matches `H_src`, see §3.3) | ✓ | ✓ | ✓ | M |
| Include / exclude by extension | – | ✓ | ✓ | M |
| Checksums: xxh64, xxh3-64, xxh128, MD5, SHA-1, SHA-256, C4 | ✓ | ✓ | ✓ | M |
| Several algorithms at once (e.g. xxh64 + MD5 for a post house) | ? | ? | ✓ | M |
| Codex / ARRIRAW / HDE | ✓ | SDK | via plugin | L |

### 1.2 Chain of custody

| Feature | Phase |
|---|---|
| ASC MHL v1.0: new generation per destination, chain file, nested histories (placement and ignore list: §3.8) | M |
| Verify an existing ASC MHL history on the source before copying, then append a generation | M |
| Legacy MHL (v1.1 `.mhl`) export: still the most widely used format in post, so it ships with the MVP | M |
| `wrangle verify <drive>`: re-check a drive against its MHL months later | M |
| Drive-to-drive / shuttle → NAS copies that extend the same history | M |
| Byte-for-byte interoperability with the Python `ascmhl` reference tool | M (test gate) |

### 1.3 Workflow (mostly ShotPut-inspired)

| Feature | Source | Phase |
|---|---|---|
| Presets: colour-coded, exportable/shareable files | ShotPut | 1 |
| Simple mode (drag, drop, go) vs Preset mode | ShotPut | 1 |
| Folder-naming tokens + custom tokens (e.g. `{production_type}`) + date formats | ShotPut | M (CLI), 1 (GUI) |
| Live preview of the final destination path before running ("job flow view") | ShotPut | 1 |
| Show drive *name*, not drive letter / mount path | ShotPut | 1 |
| Human-error guard: refuse the same source → same path twice; warn on a card already offloaded | ShotPut | M |
| Auto-start on card mount, preset picked by volume-label rule (e.g. `^A\d{3}` → Cam A) | Hedge | 1 |
| Right-click "Offload with Wrangle" in Finder (Finder Sync extension) | Hedge | 1 (macOS), L (Explorer) |
| Per-card status: Copying → Verified ×N → **SAFE TO FORMAT** | – | M |
| Global job history + searchable catalogue ("which drives hold A003C012?") | – | 1 |

### 1.4 Reports and notifications

| Feature | Source | Phase |
|---|---|---|
| TXT, CSV, JSON (machine-readable) per job | ShotPut | M |
| PDF report: errors at the top, 1–10 thumbnails per clip, option to make the first frame the first thumbnail, custom header logo, "media files only" filter | ShotPut | 1 |
| Clip metadata in reports: codec, resolution, fps, start TC, duration, camera/reel, file size | ShotPut | 1 |
| HTML report (shareable, opens anywhere) | – | 1 |
| Desktop + sound notifications | ShotPut | 1 |
| Email to multiple addresses (SMTP) | ShotPut | 1 |
| Webhook / ntfy / Slack / Telegram ("card A004 safe to format" on your phone) | – | 1 |
| Post-job hooks: run a command with the job JSON (ffmpeg proxies, Resolve, rclone upload, Frame.io) | Hedge (Helper) | 1 |

### 1.5 Explicitly out of scope at first
- Transcoding inside the app. Use a hook to ffmpeg/Resolve instead.
- LTO / LTFS writing (L). Cloud upload: use an rclone hook.
- Colour / LUT / camera reports (Silverstack territory).
- Proprietary camera SDKs bundled in the app. They are an optional plugin interface only, because of licensing (see §9).

---

## 2. Technology choices

| Layer | Choice | Why |
|---|---|---|
| Core engine | **Rust** | Memory safe, no GC pauses, single static binary, first-class access to `fcntl` / `O_DIRECT` / Win32 flags, fearless threading |
| Concurrency | OS threads + bounded channels (`crossbeam`) | Blocking disk I/O is simpler and faster on threads than async |
| Hashing | `xxhash-rust` (xxh64/xxh3), `md-5`, `sha1`, `sha2`, own C4 (SHA-512 → base58) | All pure-Rust, permissive licences |
| State / journal | SQLite (`rusqlite`, WAL mode) | Crash-safe, inspectable, single file |
| MHL | Own Rust crate `wrangle-mhl` | No Python runtime needed; checked against `ascmhl` in CI |
| Metadata | **libmediainfo** (BSD-2) first, ffprobe second | MediaInfo knows a lot of pro formats |
| Thumbnails | ffmpeg as an external binary (user-installed or downloaded on first run) | Avoids GPL/LGPL bundling headaches |
| PDF / HTML reports | **Typst** (embedded, Apache-2.0) from templates | Fast, pretty, no headless browser |
| GUI (macOS) | **SwiftUI** native app | Native DiskArbitration mount events, menu bar extra, notifications, Finder extension. Feels like a pro Mac tool. |
| GUI (Windows/Linux) | None in v1. CLI only. A later community GUI (WinUI / GTK / Tauri) uses the same daemon API. | Keep focus. Most DITs are on Mac. |
| CLI | `clap` | |
| IPC | JSON-RPC 2.0 over a Unix socket (macOS/Linux) / named pipe (Windows) | The CLI and every GUI are clients of the same daemon API (§2.2) |

**Process model:** the copy engine runs in a background **daemon** (`wrangled`). The CLI and the SwiftUI app are both thin clients of the same API. **No client parses CLI text output.** If the GUI crashes or is closed, offloads continue, and the GUI reconnects and rebuilds its state from the daemon. The daemon prevents system sleep while jobs run (macOS `IOPMAssertion`, Windows `SetThreadExecutionState`, Linux `systemd-inhibit`).

**Rejected alternatives:**
- *SwiftUI wrapping the CLI and parsing stdout:* brittle (every log change breaks the UI) and the job dies with the GUI process.
- *Rust core linked straight into the Swift app via UniFFI:* fewer moving parts, but a GUI crash kills the offload. Not acceptable for a data-safety tool. (UniFFI can still be used later for small helpers, e.g. token preview in the app, but never for the copy engine.)
- *Tauri everywhere:* cross-platform, but no Finder extension, and it feels less native on the platform that matters most.

**Core as a library from day one:** `wrangle-core` exposes a job API that emits a typed event stream (the same events as §2.2). In Phases 0–1 the CLI drives it in-process; in Phase 1b the daemon wraps the same library and forwards the same events over RPC. No engine code is rewritten when the daemon arrives.

### 2.1 Repository layout

```
wrangle/
├─ crates/
│  ├─ wrangle-core      # planner, scheduler, reader/writer/verifier, journal
│  ├─ wrangle-io        # platform I/O: uncached reads, full fsync, device identity, volume events
│  ├─ wrangle-hash      # streaming multi-hasher
│  ├─ wrangle-mhl       # ASC MHL read/write/verify, legacy MHL export
│  ├─ wrangle-media     # card-structure detection, metadata, thumbnails
│  ├─ wrangle-report    # TXT/CSV/JSON/HTML/PDF (Typst templates)
│  ├─ wrangle-notify    # desktop, sound, SMTP, webhooks
│  ├─ wrangled          # daemon + RPC server
│  └─ wrangle-cli       # `wrangle` command
├─ api/                 # JSON Schema of the daemon API (source of truth)
├─ macos/               # Xcode project: SwiftUI app, menu bar extra,
│                       #   Finder Sync extension, generated Codable types
├─ templates/           # report templates (user-overridable)
├─ fixtures/            # fake camera-card trees for tests
├─ tools/faultfs/       # fault-injection filesystem for tests
└─ docs/                # incl. VERIFICATION.md (exact algorithm, public)
```

### 2.2 Daemon API (the contract between core and UIs)

> **Frozen at 1.0.0 (Phase 1b, Wrangle 0.2.0).** The reference is now [`docs/API.md`](docs/API.md) and `api/wrangle-api.schema.json`. This section records the design. Differences from the original sketch below:
> - The socket lives in `<data dir>/run/` (and in `$XDG_RUNTIME_DIR/wrangle/` on Linux).
> - The Windows pipe name includes the user and a hash of the data folder.
> - The schema is generated from the Rust types (`wrangle-api`), and CI fails on drift.
> - `report.open` is left to the clients: `job.get` returns the report paths.
> - `settings.get/set` and the `notification` event come later, as additive changes.
> - Per-destination speed in `job.progress` comes later too.

- **Transport:** JSON-RPC 2.0, newline-delimited, over `~/Library/Application Support/Wrangle/wrangled.sock` (macOS), `$XDG_RUNTIME_DIR/wrangled.sock` (Linux), `\\.\pipe\wrangled` (Windows). Socket permissions are user-only.
- **Versioned:** `api.version` handshake. The API is **frozen at the end of Phase 1** and changed only additively afterwards.
- **Methods (requests):** `job.plan` (scan + preflight, returns the plan and warnings without writing), `job.start`, `job.pause`, `job.resume`, `job.cancel`, `job.list`, `job.get`, `card.list`, `card.status`, `volume.list`, `preset.list/get/save/delete`, `verify.start` (re-verify a drive against its MHL), `catalog.search`, `report.open`, `settings.get/set`.
- **Events (server → client stream via `subscribe`):** `volume.mounted/unmounted`, `job.state`, `job.progress` (throttled to ~10 Hz: bytes, speed per destination, limiting stage, ETA), `file.failed`, `card.safe`, `card.not_safe` (with reason), `preflight.warning`, `notification`.
- **State lives in the daemon only.** Clients hold no job state that isn't re-fetchable via `job.get` / `card.list`.
- **Schema:** the API is defined once (JSON Schema in `api/`). Rust types are generated or checked from it, and Swift `Codable` structs are generated from it. CI fails if the Rust, Swift and schema definitions drift.
- **Daemon lifecycle on macOS:** installed as a `launchd` user agent via `SMAppService` from the app bundle, so it starts at login and restarts if it crashes. The CLI from Homebrew can run the same agent standalone.

---

## 3. The copy engine (the part that must be right)

### 3.1 Job lifecycle

```
SCAN → PREFLIGHT → COPY → VERIFY → MHL → REPORT → NOTIFY → (HOOKS)
        │ fail = nothing written
```

1. **Scan.** Walk the source, build the file list (path bytes, size, mtime, inode/file-id) and detect the card type (§6). Compute a **card fingerprint**: a hash of the sorted `(relative path, size, mtime)` list plus volume UUID/label.
2. **Preflight** (all checks before writing a single byte, §5.1). Any hard failure aborts with a clear message. Soft issues need explicit confirmation.
3. **Copy.** Read once, fan out to every destination, hash inline.
4. **Verify.** According to the mode (§3.3).
5. **MHL.** Write a new ASC MHL generation in each destination's `ascmhl/` folder and update the chain file.
6. **Report, notify, hooks.**

### 3.2 Data path

```
            ┌─► hasher(s)  xxh64 / md5 / …   (source stream hash H_src)
source ─────┤
 reader     ├─► dest A writer ─► temp file ─► full fsync ─► rename ─► dir fsync
 (aligned,  ├─► dest B writer ─► …
  uncached) └─► dest C writer ─► …
```

- **Buffers.** A pool of aligned buffers (4 KiB-aligned, 8–16 MiB each, tuned by benchmark), shared with refcounts (`Arc`). One read feeds N writers with zero copies.
- **Backpressure.** Bounded channels per destination. The reader runs at the speed of the slowest destination, unless cascading is on (§3.5).
- **Hashing** runs on its own threads per algorithm. xxh3 is effectively free. MD5/SHA can become the bottleneck at NVMe speeds, so each algorithm gets its own thread and the UI shows which stage is limiting.
- **Writes go to a temp name** (`.<name>.wrangle-part`), then a **full flush**:
  - macOS: `fcntl(F_FULLFSYNC)`. Plain `fsync` does not flush the drive cache on macOS.
  - Linux: `fsync`.
  - Windows: `FlushFileBuffers`.
  
  Then preserve the mtime, **rename to the final name**, and fsync the parent directory. A half-written file can never look complete.
- **Small files** (photo cards with thousands of JPGs, sound cards): pipeline several files at once per destination on SSDs. On HDDs, keep one sequential stream.
- **Per-physical-device scheduler.** Destinations are grouped by *physical disk*, not mount point. Two partitions on one HDD get one queue, so they don't thrash. Rotational vs SSD is detected per OS.

### 3.3 Verification modes

Every mode compares hashes. "Uncached" means the read bypasses the OS page cache, so we check what is on the media, not what is still in RAM (§3.4).

| Mode | What happens | Use |
|---|---|---|
| `dest` | Inline source hash `H_src`. Then an uncached readback of every destination file → `H_dst[i]`. All must equal `H_src`. | Minimum for anything you will format. |
| `source+dest` *(on-set default)* | `dest`, plus a second, **independent, uncached** source read → `H_src2`. `H_src2` must equal `H_src`. | Camera cards. Catches flaky readers, cables and cards. A bad read during copy would otherwise produce matching but wrong copies. Hedge recommends source verification by default for the same reason. |
| `inline` | Hash only during the copy, no readback. | Copies of copies (e.g. NAS → NAS) where the original stays. **Never marks a card "safe to format".** |

- **Auto-switch rules** (Hedge-style): a regex on the source volume label/path picks the mode. Camera-card patterns → `source+dest`; shuttle drives → `dest`.
- **Duplicates already at a destination** (§1.1, §5.1) are never trusted on size/mtime/name. A skipped file counts as verified only after an uncached re-hash of the destination file equals `H_src` (the source is still read and hashed as normal). Until then it is `pending`, and it never counts toward SAFE TO FORMAT.
- **Existing hashes ("MHL awareness", hero checksum):** if the source has an ASC MHL (or legacy MHL) history, compare `H_src` with **every** hash recorded for that file in every generation, not only the latest, and treat the **original** (first) hash as the hero checksum. If the history only has another algorithm (e.g. MD5), compute that algorithm too in the same pass. Also compare size and last-modification date with the history, so a different file with the same name is caught. Any mismatch means the source is not the original: **stop and flag**.
- **Mismatch handling:**
  - Destination mismatch → delete that dest file, re-copy from the source once, re-verify. A second failure marks *that file on that destination* FAILED and the job continues.
  - Source mismatch (`H_src2 ≠ H_src`) → retry the source read up to 3×. If the reads keep disagreeing: FAILED with "source read is unstable — swap reader/cable/port and re-run". Never pick a "winning" read.

### 3.4 The cache trap (why uncached readback matters)

If you read a file straight after writing it, the OS serves it from RAM and the "verification" proves nothing. Per platform:

| OS | Uncached read | Full flush |
|---|---|---|
| macOS | `fcntl(fd, F_NOCACHE, 1)` on **both the writer and the reader** (see below) | `F_FULLFSYNC` |
| Linux | `O_DIRECT` (aligned buffers/offsets/lengths). Fallback: `fsync` + `posix_fadvise(DONTNEED)`, and log that the fallback was used | `fsync` |
| Windows | `FILE_FLAG_NO_BUFFERING` (sector-aligned) + `FILE_FLAG_WRITE_THROUGH` | `FlushFileBuffers` |

- **macOS `F_NOCACHE` is not an eviction.** It stops *new* pages entering the unified buffer cache, but a read of a page that is already cached is still served from RAM. So:
  - Destination writers open with `F_NOCACHE` as well, so written pages are never retained. Then `F_FULLFSYNC`.
  - The independent second source read (`source+dest`) can hit pages cached by Spotlight, Finder previews or another app. Before it, Wrangle tries to drop the file's cached pages (`msync(MS_INVALIDATE)` on a mapping). The report states which method was used, and `VERIFICATION.md` documents the residual risk.
  - The §8.3 cache-bypass test runs on macOS as well as Linux. It is the only proof that the readback reads the media.
- **Linux `posix_fadvise(DONTNEED)`** only drops clean pages, so it must come *after* the fsync.

- **Network destinations (SMB/NFS):** an uncached client read can still come from the *server's* cache. The report states "verified as served by NAS". An optional later feature is a small server-side agent that hashes on the NAS itself.
- **Drive-internal caches:** a full flush is the best software can do. Document this honestly in `VERIFICATION.md`.

### 3.5 Cascading

1. Rank destinations by measured write speed (quick probe in preflight + live stats).
2. Copy the source to the fast destinations in a group (e.g. 2× NVMe) and verify.
3. Once N fast copies are verified, the card is **SAFE TO FORMAT** and can go back to camera.
4. The slow destinations (HDD RAID, NAS) are fed **from a verified fast copy**. They are verified against the original `H_src`, not against the intermediate copy.
5. The MHL generation on the slow destination records the real chain: card → fast copy → slow copy.

### 3.6 Journal and resume

SQLite tables: `jobs`, `sources`, `destinations`, `files`, `file_dest_state`, `hashes`, `events`, `cards`.

- Per-file, per-destination state machine:
  `pending → writing → written(fsynced+renamed) → verified | failed`
- Every state change is committed before the next step starts.
- **Resume after a crash, power cut or unplugged drive:**
  - `verified` files are skipped. An optional quick "re-hash on resume" setting is on by default for files verified within the last N seconds before the crash.
  - `.wrangle-part` temp files are deleted and rewritten.
  - `written` but not `verified` → re-verify.
  - If the source card has changed since the job started (different fingerprint), refuse to resume and explain why.
- Pause = stop at the next buffer boundary. Resume = continue from the journal. Mid-file resume is **not** in v1: a partially written file restarts from 0. Correctness beats speed here.

### 3.7 "Safe to format" rule

A card is SAFE TO FORMAT only when **all** of these are true:
- ≥ N verified copies (preset setting, default 2) in mode `dest` or `source+dest`
- on **≥ N distinct physical devices**. Two folders on one drive count as 1. Device identity:
  - Local disks: the whole-disk identity (macOS DiskArbitration `DAMediaBSDName` of the whole disk + media UUID / serial; Linux `/sys/block` parent + serial; Windows physical drive number + serial), not the volume or partition.
  - Disk images: the device that holds the image file, through any nesting. If that can't be found (always on Windows for now), the image overlaps with every other device.
  - APFS containers, Fusion drives, software RAID / LVM: the set of underlying physical disks. Two destinations whose disk sets overlap count as 1.
  - Hardware RAID enclosures and network shares: the host only sees one logical device. Two SMB/NFS shares on the same server (same host + server-reported volume ID) count as 1.
  - **Unknown identity counts as the same device** as anything else unknown on the same bus/host. The UI says so and the user can explicitly sign off on an override, which is recorded in the report.
- every file of the scan present and verified on each of them, zero FAILED, zero skipped without explicit sign-off
- an MHL generation written on each
- the source fingerprint is unchanged between scan and the end of verification

Otherwise the UI shows **NOT SAFE** with the exact reason. Optional: a "sign-off" field (DIT/AC initials) stored in the report.

### 3.8 ASC MHL placement and ignore list

- **Placement:** each offloaded source gets its own history. The `ascmhl/` folder sits at the root of the **copied card folder** on each destination (e.g. `RAID_01/Day03/A001/ascmhl/`), not at the drive root. If a parent folder (e.g. `Day03/`) already has a history, the card's history is registered as a **nested history** in the parent's next generation, per the spec.
- **Ignore list:** every OS-junk pattern Wrangle skips (§5.2) is written into the generation's ignore patterns (`<ignore><pattern>`), together with `ascmhl`'s own defaults. Without this, `ascmhl verify` reports the skipped files as new/missing and the §8.5 interop gate fails.
- **Source verification in the MHL:** Wrangle never writes to a card, so it can't create the spec's `in-place` generation on the source (and that would need a full extra read before copying, which is impractical). Instead each destination gets a `transfer` generation whose hashes are the copy-stream hash `H_src`, confirmed by the independent second source read in `source+dest`. The generation's creator comment records the verification mode, so downstream tools and people can see that source verification happened.
- **Scale:** ASC MHL is XML. The writer streams it (no in-memory DOM), and the reader parses it in a streaming way. Tested with 100,000+ files (frame-based and stills workflows).
- **Process info:** each generation records the creator tool (`Wrangle <version>`), host, the hash algorithms, and the process type (`in-place` / `transfer`), so the chain of custody in §3.5 is readable by any ASC MHL tool.

---

## 4. Naming, tokens and presets

- Tokens: `{production} {date:%Y%m%d} {shootday} {unit} {camera} {reel} {card_label} {source_name} {dest_name} {counter:03} {operator} {machine}` plus any **custom token** (name + value, reusable).
- The preset file is TOML, which is human-readable and diffable, and easy to share in a team Git repo or by email. It holds a colour, tokens, destinations (by **volume name/UUID**, not path), verification mode, hash algorithms, filters, reports, notifications, hooks and auto-start rules.
- **Live path preview** for every destination before running.
- **Card structure is never renamed or reorganised.** Tokens only build the *parent* folders. Camera folder trees (e.g. `A001_C001_0101AB.RDM/`) are copied untouched.
- **Shoot-day override:** don't trust the laptop clock for `{date}`. Show it and let the user correct it (§5.6).

---

## 5. Edge cases (and the defined behaviour for each)

### 5.1 Preflight (fail before writing)

| Case | Behaviour |
|---|---|
| Not enough free space on a destination | Hard fail. Needs total size + 1 % + MHL/report margin. |
| A file > 4 GiB going to FAT32 | Hard fail, list the files. |
| A destination is inside the source (or vice versa) | Hard fail. |
| Two destinations on the same physical disk | Warn: "counts as ONE copy for safe-to-format". |
| A destination is read-only / not writable / write test fails | Hard fail. Preflight writes and deletes a probe file. |
| Name illegal on the destination FS (Windows `<>:"/\|?*`, trailing dot/space, `CON`/`AUX`/`NUL`/`COM1`…; `:` on macOS) | Hard fail with a list. No silent renaming of camera files. |
| Path too long (Windows > 260 without `\\?\`, other FS limits) | Use long-path APIs. If still too long, hard fail. |
| Case collision on a case-insensitive destination (`clip.MOV` + `Clip.mov`) | Hard fail with a list. |
| Unicode normalisation collision (NFC vs NFD, e.g. macOS ↔ Windows) | Compare on a normalised key and fail on a collision. Store original bytes. |
| Destination folder already exists | Policy per preset: *merge with duplicate detection* (default), *suffix* `_2`, or *fail*. **Never overwrite silently.** |
| A different file with the same name exists at the destination | Never overwrite. Fail that file or suffix it, per policy. Logged. |
| Same card fingerprint already offloaded to these destinations | Warn "already offloaded on <date> by <job>". Option to verify the existing copies instead. |
| Same source → same path twice in one queue | Hard fail (ShotPut-style human-error guard). |
| Laptop clock looks wrong (before build date / far from file dates) | Warn, show the `{date}` preview. |
| Boot disk nearly full (logs, thumbnails, DB) | Warn. Thumbnails can go to a destination instead. |

### 5.2 Source problems

| Case | Behaviour |
|---|---|
| Read error (EIO, bad sector) | Retry with backoff (3×). Then mark the file FAILED and continue the other files. The card is never "safe". The report puts it at the top. |
| Unstable reads (`H_src2 ≠ H_src`) | See §3.3. Advise swapping the reader/cable/port. |
| A file changes during the copy (size/mtime/fingerprint drift, e.g. a recorder still writing, network source) | Re-stat after reading. On a change, FAILED "source modified during copy". |
| Card removed mid-job | Pause the job as "source lost". Resume when the same fingerprint returns. Refuse if it differs. |
| Zero-byte files | Copy and hash them (a valid hash exists). Flag them in the report, because they are often a camera fault. |
| Spanned clips (RED, Sony/Canon clips continuing on the next card) | Copy the card structure untouched. Detect and **flag spans** so the user knows card B belongs with card A. |
| Hidden camera files (dotfiles, sidecars, `.RMD`, XML) | **Copy everything** except an explicit OS-junk ignore list. |
| OS junk (`.DS_Store`, `._*` AppleDouble, `.Spotlight-V100`, `.fseventsd`, `.Trashes`, `System Volume Information`, `$RECYCLE.BIN`) | Ignored by default (editable list). Every ignored file is listed in the report, and every pattern goes into the MHL ignore list (§3.8). |
| macOS writes junk *to* the card on mount (Spotlight, fseventsd) | Can't fully stop this. Wrangle never writes to sources itself (read-only opens) and documents the recommended setup: `mdutil -i off` / a privacy exclusion. |
| Symlinks | Don't follow by default. Record them in the report. Option to follow. |
| Extended attributes / resource forks | Option to copy (macOS). They are not part of the hash, matching MHL semantics. Reported. |
| Source holds an ASC MHL history | Verify against it first. A mismatch is a hard stop. Then append a generation on the destinations. |
| Huge single files (hundreds of GB, Codex/ARRIRAW) | Streaming, progress per file, ETA. A resume restarts that file (§3.6). |
| Read-only files on the card | Copy them. Make the destination copies writable or preserve the permissions, per preset (default: preserve). |

### 5.3 Destination problems

| Case | Behaviour |
|---|---|
| Disk full mid-copy (ENOSPC despite preflight, e.g. another app writing) | Stop that destination, keep the others running. The job is "partial". Resume once space is freed. |
| Destination unplugged mid-copy | Mark that destination "lost", continue the rest. On reconnect (matched by volume UUID), resume it from the journal. |
| Readback mismatch (bad cable, failing drive, bad RAM) | Re-copy once. A second failure is FAILED + "suspect destination hardware". |
| Readback mismatch on *all* destinations for the same file | Suspect the source read or host RAM: re-read the source, flag it loudly. |
| Slow destination dragging everyone down | Show per-destination speed. Suggest cascading. |
| HDD + parallel jobs → thrashing | Per-physical-disk scheduler (§3.2). |
| Antivirus / indexing slowing writes (Defender, Spotlight) | Detect throughput drops, suggest exclusions, optionally write `.metadata_never_index`. |
| Network share drops / SMB reconnects | Treat as an unplugged destination. Verification labelled "as served by NAS". |
| Timestamp precision (FAT 2 s, exFAT 10 ms) | Never compare mtimes for verification, only hashes. Preserve mtimes as well as the FS allows. |
| Filesystem doesn't support needed features (xattrs, long names) | Preflight warns. Data copy unaffected. |

### 5.4 Host and machine problems

| Case | Behaviour |
|---|---|
| Laptop goes to sleep | Prevented while jobs run. If it happens anyway (lid close), the journal resumes. |
| Power loss / kernel panic | SQLite WAL + full fsync ordering → resume as §3.6. |
| GUI crash / user quits the GUI | The daemon keeps going. Quitting the daemon with active jobs needs confirmation. |
| Bad RAM | Mismatches across all destinations are flagged as a "possible host problem" (§5.3). |
| Two GUI windows / CLI + GUI at once | Same daemon. The job queue is the single source of truth. |
| Drive letters / mount points change (Windows, Linux) | Destinations are identified by volume UUID + label, never by letter. |
| Permissions: macOS Full Disk Access, removable-volume access | First-run wizard checks and explains this. |

### 5.5 Workflow / human errors

| Case | Behaviour |
|---|---|
| User wants to format a card that is not safe | Big red NOT SAFE status with the reason. The app never formats cards itself (v1). |
| Same card label reused after formatting (A001 every day) | Identity = fingerprint, not label. A reused label with different content is a new card. |
| Reel name typo | Preview + warn when a reel/card name doesn't match the preset's pattern. |
| Mixed cameras on one job | Each source gets its own tokens (`{camera}` from a label rule or a prompt). |
| Offloading from a shuttle drive to the NAS days later | `dest` mode, verify against the existing MHL, append a generation. Same chain of custody. |
| "Where is this clip?" | The catalogue search covers every job ever run, including offline drives. |

### 5.6 Reports and metadata failures
- A metadata/thumbnail failure **never** fails the offload. Show "no thumbnail" plus the reason.
- Thumbnails and metadata are read **from a verified destination, not the card**, after verification, at low I/O priority. The card can be released sooner.
- Reports are written to every destination (`_reports/`) and the local library.
- All times in reports use local time + UTC offset. Report the app version, OS, machine name, hash algorithms, verification mode and any cache-bypass fallback used.

---

## 6. Camera-card awareness

Detection by folder signature. Used for labels, span detection, metadata and "don't break this structure" warnings.

| Family | Signature (examples) |
|---|---|
| ARRI (MXF/ARRIRAW, ProRes) | `*.mxf` / `*.mov` with ARRI naming `A001C001_…`, reel folders |
| RED | `*.RDM/`, `*.RDC/`, `_001.R3D` spans |
| Sony | `XDROOT/` or `PRIVATE/M4ROOT/`, XML sidecars, `.MP4`/`.MXF` |
| Canon | `CONTENTS/CLIPS001/`, `.CRM`/`.MXF`/`.MP4` |
| Blackmagic | `.braw` + sidecar `.sidecar` |
| Panasonic | `PRIVATE/PANA_GRP/`, `CONTENTS/` |
| DSLR / mirrorless / GoPro / drones | `DCIM/` |
| Sound (Sound Devices, Zoom) | `.WAV` BWF with iXML |

- Metadata comes from libmediainfo, then ffprobe.
- **Proprietary SDKs** (ARRI, RED, Sony RAW, BRAW, Codex HDE) can't be shipped in an open project. Offer a **plugin interface** (a separate process speaking JSON) so users can install vendor tools themselves. Codex/HDE decoding is "later".

---

## 7. Interfaces

### 7.1 CLI (MVP)

```bash
wrangle offload /Volumes/A001 \
  --dest /Volumes/SHUTTLE_1 --dest /Volumes/RAID_01 \
  --preset feature.toml \
  --mode source+dest --hash xxh64,md5 \
  --report pdf,csv,json

wrangle verify /Volumes/RAID_01/Day03         # re-check against ASC MHL
wrangle status                                 # jobs + card safe-to-format states
wrangle resume <job-id>
wrangle find A003C012                          # catalogue search
wrangle bench --src … --dest …                 # reproducible speed test
```

- `--json` output on every command for scripting.
- Exit codes are meaningful: 0 = all verified, 1 = usage or internal error, 2 = partial, 3 = failed, 4 = preflight refused.

### 7.2 macOS app (v1, SwiftUI)
- A pure client of the daemon API (§2.2). It starts the daemon via `SMAppService` if it isn't running.
- **Native integrations:** DiskArbitration for instant card detection (the daemon also watches, the app only shows it), `UserNotifications`, a `MenuBarExtra` with live job/card status, a Finder Sync extension for right-click "Offload with Wrangle", drag & drop of volumes/folders onto destinations, Shortcuts/App Intents ("Start offload with preset X") later.
- **Main screen:** sources on the left (detected cards with type icons), destinations on the right (drive name, free space, speed), a big "Go" button, a path preview under each destination.
- **Job view:** per-file progress, per-destination speed, the limiting stage (read/write/hash), ETA, and stage progress (copy / verify / MHL / reports).
- **Card wall:** every card today, each one green SAFE / amber IN PROGRESS / red NOT SAFE, with the reason.
- **History + search.**
- **Preset editor** with colours, tokens and auto-start rules.
- **Menu bar icon** showing active jobs and today's card wall.
- **Target:** macOS 14+ (modern SwiftUI, `MenuBarExtra`, `SMAppService`), Apple Silicon + Intel universal binary.

### 7.3 Windows / Linux
- v1 = CLI + daemon only, fully featured (every feature is reachable from the CLI, the GUI adds no engine logic).
- A GUI for these platforms is a later or community project built on the same frozen API.

---

## 8. Testing (release gate for a data-safety tool)

1. **Fault-injection filesystem** (`tools/faultfs`, FUSE on Linux/macOS + an in-process `Volume` trait mock). It injects bit flips on read, bit flips on write, short reads/writes, EIO at offset X, ENOSPC at byte Y, and "device vanished" mid-file. Every scenario in §5 has an automated test asserting **no false "verified"/"safe"** result.
2. **Linux device-mapper tests** (`dm-flakey`, `dm-error`, `dm-delay`) in CI for real block-level failures.
3. **Cache-bypass test** (macOS **and** Linux, plus Windows when supported): write, corrupt the file on disk behind the page cache (via raw device / second mount / a disk image attached without caching), then verify → the test must FAIL the file. If it passes, the cache bypass is broken. A second variant pre-warms the cache by reading the file normally before the corruption, to catch the macOS `F_NOCACHE` trap (§3.4).
4. **Property tests** (`proptest`) for the planner, tokens, name legality and collision detection. **Fuzzing** (`cargo-fuzz`) for the MHL parser.
5. **MHL interoperability:** every generation Wrangle writes must pass `ascmhl verify` (Python reference), and Wrangle must verify histories created by `ascmhl`. Runs in CI.
6. **Card fixtures:** tiny fake trees for every camera family in §6 (real structure, dummy payloads).
7. **Manual hardware checklist** per release, on macOS, Windows and Linux: yank the card, yank each destination, pull the power cable, sleep the lid, fill the disk, bad USB cable, USB hub, exFAT/APFS/NTFS/HFS+/ext4 destinations, SMB share.
8. **Soak test:** 2 TB+ mixed tiny/huge files, three destinations, repeated nightly on a test rig.
9. **Benchmarks** (`wrangle bench` + scripts in `docs/BENCHMARKS.md`): the same card, same drives and same verification mode against rsync, Hedge OffShoot and ShotPut Pro (trial versions). Publish the method and raw numbers, including where Wrangle loses.

**Release rule:** no release while any test in 1–5 fails, or with any open "data integrity" issue.

---

## 9. Licensing and project

- **Code licence:** choose between:
  - **MPL-2.0** (file-level copyleft: improvements to Wrangle files stay open, embedding in other apps allowed). *Recommended.*
  - **GPL-3.0** (strongest "stays open", blocks closed commercial forks).
  - **Apache-2.0/MIT** (maximum adoption, allows closed forks).
- **ffmpeg** is called as an external binary, never linked → no licence contamination.
- **Vendor SDKs** go through the plugin interface only, installed by the user.
- **Liability:** the standard "as is" disclaimer, like every commercial tool has. Being open plus `VERIFICATION.md` and detailed logs is the real trust argument. The DIT's logs and MHLs are their proof of a good handover.
- **Distribution:** GitHub releases. The macOS app is a signed + notarised `.app` (Apple Developer account, €99/yr) bundling the daemon + CLI, distributed outside the Mac App Store. The App Store sandbox would get in the way of raw volume access, uncached I/O and the launchd agent. Homebrew cask (app) + formula (CLI only). Windows: signed CLI via winget. Linux: CLI as .deb/AppImage + Cargo.
- **Docs:** README, `VERIFICATION.md`, `BENCHMARKS.md`, a DIT quick-start ("first offload in 2 minutes"), a preset cookbook.

---

## 10. Roadmap

| Phase | Content | Exit criterion |
|---|---|---|
| **0 — Spike** (1–2 weeks) | Rust CLI: 1 source → 2 dests, xxh64, uncached readback, full fsync, temp + rename. macOS + Linux. First benchmark. | Cache-bypass test (§8.3) passes. Speed within a reasonable range of the drives' raw speed. |
| **1 — MVP CLI** | Journal/resume, all hash algos, three verification modes, preflight (§5.1), source edge cases, ASC MHL write/verify, legacy MHL 1.1 export, TXT/CSV/JSON reports, safe-to-format logic, catalogue DB, `bench`. | Fault-injection suite + ascmhl interop green. Used on a real shoot, with at least one real camera card checked by tools that share no code with Wrangle: `ascmhl` re-hashes the copy, and `diff -rq` finds nothing missing or different between card and copy (apart from `ascmhl/` and ignored OS files). |
| **1b — API freeze** | Daemon API (§2.2) complete and frozen, JSON Schema + generated Swift types, CLI fully moved onto the API. | CLI does everything through the daemon. Schema drift check green in CI. |
| **2 — v1 macOS app** | SwiftUI app + menu bar extra + Finder extension, presets/tokens/preview, auto-start on mount, PDF/HTML reports with thumbnails + metadata, notifications, hooks, cascading. Windows CLI support. | Manual hardware checklist passes (macOS app; CLI on Windows + Linux). Two DITs other than us use it on paid jobs. |
| **3 — Pro** | Right-click integration, plugin interface (vendor SDKs), NAS agent, mid-file resume with chunk hashes, LTO/LTFS, team catalogue sharing. | Driven by community demand. |

**Who / how:** the core engine and platform I/O (Rust) is the hard part and should come first. The SwiftUI app can start in parallel once the daemon API is frozen (Phase 1b). Until then, UI work uses a mock daemon that replays recorded event streams. Build it in Claude Code, repo public from day one, issues labelled `data-integrity` treated as blocking.

---

## 11. Open decisions
1. ~~Name~~ **Decided: Wrangle.** Repo: github.com/joennespreuwers/wrangle (public). The `wrangle` crate was still free on crates.io on 2026-12-03; still to do: reserve it, and a domain.
2. Licence: MPL-2.0 vs GPL-3.0 (§9).
3. Default number of copies for SAFE TO FORMAT: 2 or 3?
4. Default hash: xxh64 (widest compatibility with post) or xxh128 (more modern)? Proposal: **xxh64 default**, xxh128 optional, MD5 as an add-on for post houses that ask.
5. Ship ffmpeg automatically on first run, or require the user to install it?
6. Minimum macOS version: 14 (proposed) or 13 for older DIT carts?
7. Should Wrangle ever format cards itself? Proposal: **no** in v1. Formatting stays in-camera, which is industry practice anyway.

---

## Sources consulted
- Hedge OffShoot product page and blog (source verification, verification modes, ASC MHL, cascading): hedge.co/products/offshoot, hedge.co/blog/offshoot-24-3, hedge.co/blog/it-s-all-about-the-source, hedge.co/blog/asc-mhl
- ShotPut Pro: imagineproducts.com/product/shotput-pro; Newsshooter on v2022 (tokens, PDF options, job views) and 2024.1 (duplicate detection, extension filters); ShotPut changelog (MHL output, errors at top of PDF, multi-email notifications, drive names, duplicate-offload guard)
- OWC Copy That (MHL/PDF/TXT/CSV reports, published benchmark method)
- Hedge, "MHLs — the Good, the Bad, and the Better" (2023-10-03): MHL awareness / hero checksum, ASC MHL has no notion of source verification, XML scalability, S3 multipart checksums (out of scope: cloud goes through an rclone hook)
- ASC MHL: ASCMHL Specification v1.0 (theasc.com), `ascmhl` on PyPI (MIT; hash formats xxh64/xxh3-64/xxh128, MD5, SHA-1, SHA-256, C4)
- Existing open-source attempts: thejoltjoker/offload, TuxDigital forum thread (no open-source offload manager found)
