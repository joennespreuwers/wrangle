# Wrangle

A free, open-source tool for offloading camera cards: one source copied to
several drives, with every copy verified against what is really on the media.
It runs on macOS, Linux and Windows.

> **Status: Phase 0 (early spike). Do not use it as your only offload tool on
> a paid shoot yet.** It copies and verifies, but it has no crash-safe resume,
> no ASC MHL and no SAFE TO FORMAT status yet. See [`plan.md`](plan.md) for
> the roadmap.

## What it does today

```bash
wrangle offload /Volumes/A001 --dest /Volumes/SHUTTLE_1 --dest /Volumes/RAID_01
```

- Reads the card **once** and writes every destination in parallel, hashing
  the stream (xxh64).
- Writes to a temp name, flushes to stable storage (`F_FULLFSYNC` on macOS),
  and only then renames into place with a rename that never overwrites. A
  half-written file never looks complete.
- Verifies by reading every destination back **uncached** (from the drive,
  not RAM), plus a second independent read of the card (`--mode source+dest`,
  the default).
- Refuses before writing anything if a destination is missing, nested in the
  source, given twice, already holds the folder, isn't writable or is too
  full.
- Skips OS junk (`.DS_Store`, `._*`, `.Spotlight-V100`, …) and copies
  everything else, including hidden camera sidecars and empty folders.
- `--json` prints a full machine-readable report.

Exit codes: `0` all verified, `1` usage or internal error, `3` failed,
`4` preflight refused (nothing written).

The exact verification algorithm, and the test that proves the cache bypass
works, are in [`docs/VERIFICATION.md`](docs/VERIFICATION.md). Benchmarks,
including where Wrangle is slower, are in
[`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

## Install

```bash
cargo install wrangle
```

Or build from source:

```bash
cargo build --release
```

## Development

```bash
cargo test --workspace
```

To run the cache-bypass test (macOS: no root needed; Linux: needs root for a
loop device):

```bash
WRANGLE_CACHE_TEST=1 cargo test -p wrangle-io --test cache_bypass
```

Workspace layout:

| Crate | Role |
|---|---|
| `wrangle` (`crates/wrangle-cli`) | the `wrangle` command |
| `wrangle-core` | scan, preflight, copy, verify; emits events |
| `wrangle-io` | platform I/O: uncached reads, full flushes, no-replace rename |
| `wrangle-hash` | streaming hashers |

Issues labelled `data-integrity` block releases.

## Licence

[Mozilla Public License 2.0](LICENSE).
