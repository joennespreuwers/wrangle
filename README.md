# Wrangle

A free, open-source offload tool for DITs and camera assistants. Wrangle
copies a camera card to several drives at once, verifies every copy against
what is really on the media, writes ASC MHL, and tells you when the card is
**safe to format**. It runs on macOS, Linux and Windows.

## Features

**Copy**

- Reads the card **once** and writes every destination in parallel, hashing
  the stream with one or more algorithms (`--hash xxh64,md5`; also xxh3,
  xxh128, sha1, sha256, c4).
- Writes to a temp name, flushes to stable storage (`F_FULLFSYNC` on macOS),
  and only then renames into place with a rename that never overwrites. A
  half-written file never looks complete.
- Copies everything on the card, including hidden camera sidecars and empty
  folders, and skips only OS junk (`.DS_Store`, `._*`, `.Spotlight-V100`, …).
  The card's own folder structure is never changed.
- Never overwrites. If the card folder is already on a drive (an earlier
  offload, or a card that has since shot more clips), Wrangle merges into it:
  files already there are re-read and compared with the card, never trusted
  on name or size, and only missing files are copied. A different file with
  the same name fails and is left untouched. A folder that holds a
  *different* card (two cards both called `Untitled`) is refused, never
  mixed. `--existing suffix` copies into `A001_2` instead (the same name on
  every drive); `--existing fail` refuses.
- Copies single files or folders too (`--only`, or just name the files), with
  the same verification and MHL. The rest of the card can be added later. A
  partial copy is never reported SAFE TO FORMAT.

**Verify**

- Reads every destination back **uncached** (from the drive, not RAM), plus a
  second independent read of the card (`--mode source+dest`, the default).
- A bad copy is re-copied once, then reported as a suspect drive, cable or
  port.
- Names the drive when one becomes very slow or stops responding mid-job,
  instead of just crawling along. Pause and cancel still work when a drive
  hangs.
- `wrangle verify` re-checks a drive against its MHL at any time later.

**ASC MHL**

- Writes an ASC MHL generation on every verified destination (and, with
  `--legacy-mhl`, an MHL 1.1 file).
- A card that already carries MHL history is checked against **every** hash
  recorded in it; a mismatch fails the file.
- Interop is tested against the `ascmhl` reference tool in CI.

**SAFE TO FORMAT**

- Shown only when N copies (`--copies`, default 2) are verified, with MHL, on
  separate **physical** drives (two folders on one disk, a disk image on
  the same disk, or a copy on the card's own device, don't count), with no failures and an unchanged card.
- Otherwise **NOT SAFE**, with every reason.
- Some USB bridges and RAID boxes report no drive identity; copies on those
  don't count unless you sign off that the drives are separate
  (`--unknown-drives-are-separate <initials>`), which the report records.

**Crash-safe**

- Every step is recorded in a journal (SQLite) before the next one.
- Ctrl-C pauses, and so does a pulled card. An unplugged or full destination
  drops out while the others finish.
- `wrangle resume` continues without re-copying verified files (it re-reads
  them, in case a drive was swapped), never deletes a file it didn't write,
  and refuses a card whose contents changed. A card that comes back at
  another path (`NO NAME 1`) or a drive in another dock: `--source <path>`,
  `--dest <n>=<path>`.

**Checks before copying**

- Refuses before writing anything if a destination:
  - is missing, nested in the source, or given twice;
  - already holds the folder, isn't writable, or is too full;
  - can't store a file name (Windows/exFAT rules, case or Unicode
    collisions);
  - can't hold a file (over 4 GB on FAT32).
- Warns when a card was already offloaded.

**Naming, reports and catalogue**

- `--name A001` names the card's folder when the card mounts as `Untitled`.
- Folder naming with tokens
  (`{production}/{date:%Y%m%d}_Day{shootday:02}/{camera}`, `{dest_name}` for
  the drive's name) and TOML presets. `--dry-run` shows the final paths first.
- Presets can name destination drives by volume label or UUID instead of a
  path, so a changed mount point or drive letter doesn't matter
  (`wrangle volumes` lists them).
- TXT, CSV and JSON reports, problems first, in `_reports/` next to the card
  on every destination and in a local library.
- Every job goes into a searchable catalogue (`wrangle find`).
- `--json` on every command for scripting.

**Runs in the background**

- Offloads run in a small background service, `wrangled`. The CLI starts it
  on first use, and it exits when idle. Closing the terminal, or losing the
  SSH session, doesn't stop an offload: `wrangle status` lists jobs and
  `wrangle watch <job>` picks one up again.
- The CLI and the upcoming macOS app use the same
  [daemon API](https://github.com/joennespreuwers/wrangle/blob/main/docs/API.md)
  (JSON-RPC, version 1.3, generated Swift types). It only grows: a client
  written for 1.0 keeps working. Your own tools can use it too.

## Usage

```bash
wrangle offload /Volumes/A001 --dest /Volumes/SHUTTLE_1 --dest /Volumes/RAID_01
wrangle offload /Volumes/Untitled --name A001 --dest /Volumes/RAID_01
wrangle offload /Volumes/A001/CLIPS/A001C003.MOV --dest /Volumes/RAID_01   # one or more files
wrangle offload /Volumes/A001 --only CLIPS/A001C003.MOV --dest /Volumes/RAID_01   # same, in the card's own folders
wrangle offload /Volumes/A001 --preset feature.toml --date 2026-12-03 --dry-run
wrangle offload /Volumes/A001 --dest /Volumes/RAID_01 --detach   # start, return at once
wrangle watch <job-id>           # follow a running job (or see how it ended)
wrangle pause <job-id>           # or Ctrl-C while following it
wrangle resume <job-id>          # after a pause, crash or unplugged drive
wrangle resume <job-id> --source "/Volumes/NO NAME 1"   # the card came back at another path
wrangle verify /Volumes/RAID_01/Day03/A001   # re-check a drive against its MHL (Ctrl-C stops it)
wrangle find A003C012            # which drives hold this clip?
wrangle status                   # recent jobs
wrangle volumes                  # drive labels and UUIDs, for presets
wrangle bench --dest /Volumes/SHUTTLE_1      # reproducible speed test
wrangle daemon status            # the background service (also: stop, install)
```

Set `WRANGLE_HOME` to use another data folder (journal, presets, reports).
That folder also gets its own daemon.

Exit codes: `0` all verified, `1` usage or internal error, `2` partial (a
destination dropped out; resume), `3` failed, `4` preflight refused (nothing
written), `5` paused or cancelled (resume). Exit `0` does not by itself mean
SAFE TO FORMAT: check the verdict (or `safe_to_format` in `--json`).

The exact verification algorithm, and the test that proves the cache bypass
works, are in [`docs/VERIFICATION.md`](https://github.com/joennespreuwers/wrangle/blob/main/docs/VERIFICATION.md). Benchmarks,
including where Wrangle is slower, are in
[`docs/BENCHMARKS.md`](https://github.com/joennespreuwers/wrangle/blob/main/docs/BENCHMARKS.md).

## Install

Download a build for macOS (Apple Silicon and Intel), Linux (x86-64 and ARM,
any distribution) or Windows from the
[releases page](https://github.com/joennespreuwers/wrangle/releases), and
unpack it anywhere. Or, with Rust installed:

```bash
cargo install wrangle
```

Both give you `wrangle` and the daemon, `wrangled`. Keep them in the same
folder, because the CLI starts the `wrangled` next to it.

The builds are not signed by Apple or Microsoft yet. If macOS blocks them
after a download in a browser, clear the quarantine flag in the unpacked
folder:

```bash
xattr -d com.apple.quarantine wrangle wrangled
```

To check that a download was built from this repository:

```bash
gh attestation verify <file> --repo joennespreuwers/wrangle
```

Or build from source:

```bash
cargo build --release
```

## Development

```bash
cargo test --workspace
```

The release gate is the fault-injection suite
(`crates/wrangle-core/tests/faults.rs`): the real engine runs on a volume
that flips bits, drops writes, returns EIO, fills up and vanishes, and every
run must make no false "verified" or "safe" claim. For a longer random sweep:

```bash
WRANGLE_FAULT_SEEDS=500 cargo test --release -p wrangle-core --test faults
```

To run the cache-bypass test (macOS: no root needed; Linux: needs root for a
loop device):

```bash
WRANGLE_CACHE_TEST=1 cargo test -p wrangle-io --test cache_bypass
```

Workspace layout:

| Crate | Role |
|---|---|
| `wrangle` (`crates/wrangle-cli`) | the `wrangle` command (and the `wrangled` binary) |
| `wrangled` | the daemon: runs jobs, serves the API, writes reports |
| `wrangle-api` | the daemon API: types, schema, client (frozen, see `docs/API.md`) |
| `wrangle-core` | scan, preflight, copy, verify, journal, resume, SAFE TO FORMAT; emits events |
| `wrangle-io` | platform I/O: uncached reads, full flushes, no-replace rename, device identity |
| `wrangle-hash` | streaming hashers (xxHash, MD5, SHA-1/256, C4) |
| `wrangle-mhl` | ASC MHL v1.0 read, write and verify |
| `wrangle-report` | TXT, CSV and JSON job reports |

The API's schema (`api/wrangle-api.schema.json`) and Swift types
(`macos/WrangleAPI`) are generated from `wrangle-api`. After changing it,
run `cargo run -p wrangle-api-gen` and commit the result. CI checks that
they are current and that the change is additive.

Issues labelled `data-integrity` block releases.

## Licence

[Mozilla Public License 2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
