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

## Run 2: 2026-12-03, Phase 1 (0.1.0), `wrangle bench`

Machine: Apple M3 Pro, macOS 26.5.1, internal SSD (APFS). Again **source and
both destinations on the same internal SSD**. Command:

```bash
wrangle bench -d <dir1> -d <dir2> --size-mib 4096 --files 4 -m <mode> --hash <algos>
```

4.3 GB in 4 files to 2 destinations, one run each (not interleaved, no
medians). Includes the journal commits and the MHL write.

| Hash | Mode | Copy | Copy rate (source) | Verify (3 parallel streams) |
|---|---|---|---|---|
| xxh64 | source+dest | 6.6 s | 648 MB/s | 2.1 s |
| xxh64 | inline | 3.9 s | 1090 MB/s | none |
| xxh3 | source+dest | 3.8 s | 1130 MB/s | 2.0 s |
| xxh3 | inline | 5.9 s | 728 MB/s | none |
| xxh64 + md5 | source+dest | 11.7 s | 366 MB/s | 2.4 s |
| xxh64 + md5 | inline | 8.1 s | 532 MB/s | none |

Observations:

- **Single runs on one SSD are too noisy to rank xxh64 against xxh3.** Copy
  work is identical in both modes, yet the xxh64 and xxh3 rows swap places
  between modes. SSD write-cache and thermal state from the previous run
  dominate. Interleaved, repeated runs on separate drives are still to do.
- **MD5 is the bottleneck when requested.** It runs on its own thread, but a
  single MD5 stream tops out around 500–700 MB/s on this CPU, so the copy is
  capped there. Use MD5 only when a downstream tool needs it; xxh64 or xxh3
  alone keep up with a fast card reader.
- Verify reads back about 13 GB (the source and both destinations, in parallel) in
  about 2 s from the internal SSD. That is far above what external drives
  deliver, so on real hardware verify time is set by the slowest drive.

## To do

- Real hardware: CFexpress/SD reader → 2 external NVMe, and → HDD RAID.
- Repeated, interleaved runs with medians.
- Compare with Hedge OffShoot and ShotPut Pro (trial versions) using the same
  card, drives and verification mode.
- Linux and Windows runs.
