# Benchmarks

Method first, numbers second, including where Wrangle loses.

## Method

- Release build (`cargo build --release`).
- Dataset: one 4.0 GB file of random data (a "clip") plus 400 files of 250 KB
  (a "photo card"), 4.1 GB in total. Random data, so compression and dedup in
  the storage can't help.
- Two destinations. Times are wall-clock for the whole command, including the
  final flushes.
- Baseline: `cp -R` to each destination followed by `sync`. Note that this is
  **not** a fair comparison: `cp` doesn't verify and on macOS `sync` doesn't
  flush drive caches the way `F_FULLFSYNC` does.

## Run 1: 2026-12-03, Phase 0 spike

Machine: Apple M3 Pro, macOS 26.5, internal SSD (APFS). **Source and both
destinations were on the same internal SSD**, so these numbers measure the
pipeline overhead, not a real card → 2 drives offload.

| Command | Wall time | Notes |
|---|---|---|
| `wrangle offload -m source+dest` | 12.1 s | copy 9.9 s (415 MB/s source rate, 830 MB/s written in total); verify 2.1 s (12.3 GB read uncached across 3 parallel streams) |
| `wrangle offload -m inline` | 7.7 s | copy only, 536 MB/s source rate |
| `cp -R` ×2 + `sync` | 7.3 s | no verification |

Observations:

- Copy without verification is roughly on par with `cp` + `sync`.
- Copy in `source+dest` mode was slower than in `inline` mode here, even
  though copy work is identical. Not yet explained; possibly SSD thermal or
  write-cache state from the preceding run. To be measured with repeated,
  interleaved runs.
- **Small files are expensive**: every file gets its own `F_FULLFSYNC` on
  every destination. The engine test with 1,500 small files takes ~14 s.
  Plan §3.2 (pipelining several files per destination on SSDs) addresses this.

## To do

- Real hardware: CFexpress/SD reader → 2 external NVMe, and → HDD RAID.
- Repeated, interleaved runs with medians.
- Compare with Hedge OffShoot and ShotPut Pro (trial versions) using the same
  card, drives and verification mode.
- Linux and Windows runs.
