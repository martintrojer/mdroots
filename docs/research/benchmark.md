# Language server benchmark: mdroots vs zk vs marksman

mdroots, [zk](https://github.com/zk-org/zk) and
[marksman](https://github.com/artempyanykh/marksman) timed as language
servers on generated notebooks of 1,000 and 10,000 notes.

## Reproduce

```
cargo build --release -p mdroots-cli && python3 bench/compare/run.py --mdroots target/release/mdroots
```

Requirements, options and isolation: [bench/compare](../../bench/compare/README.md).
Numbers differ on another machine or load.

## Versions and machine

| | |
|---|---|
| mdroots | release build of commit `a5b1da5` (post-0.4.2), rustc 1.99.1 |
| mdroots machine | AMD Ryzen 7 5700X3D (8 cores / 16 threads), 31 GiB RAM, NixOS, Linux 7.4, btrfs; Python 3.14.10 |
| zk | 0.15.7 (carried forward from the 0.4.1 VM run) |
| marksman | 2026-02-08 (carried forward from the 0.4.1 VM run) |
| zk/marksman machine | AMD EPYC Genoa VM, 96 vCPUs, 235 GB RAM, CentOS Stream 9, Linux 6.16, btrfs; Python 3.12.16 |

`zk` and `marksman` were not installed on the Ryzen host, so only the
`mdroots` columns were re-measured here (using the same `bench/compare/gen.py`,
`bench/lspbench.py`, and `bench/compare/report.py` isolation and 5-run
methodology). Cross-tool timings are therefore across two different Linux
x86_64 machines; the 0.4.1 same-machine `mdroots` figures (`3fecfee` on the
EPYC VM) are noted below for reference.

Linux has no `phys_footprint`, so memory is peak RSS here. The earlier
macOS run, with `phys_footprint`, is summarised under
[Earlier run on macOS](#earlier-run-on-macos-029).

## Notebooks

`bench/compare/gen.py N DIR` is deterministic: the generator of
`crates/mdroots/examples/bench_root.rs` (same LCG, seed 42, same words).
Each note has:

* frontmatter `title`/`tags` and `# Note i`;
* four 60-word paragraphs, two `##` headings and two inline `#topicN` tags;
* five `[[note-NNNNN]]` links, of which 1 in 50 is a broken `[[missing-k]]`.

Plus a `.zk/config.toml` (wiki links, `dead-link = "error"`) and an empty
`.marksman.toml`. The 1k notebook has 112 broken links (3.9 MB); the 10k
one has 1,049 (39 MB).

The probe page `note-00000.md` has four valid links, `[[missing-probe]]`
on line 23, and a bare `[[` on line 25, where completion is requested.

## Method

`bench/lspbench.py` is a stdio LSP client that times one server process:

* Times are **ms since the server process was spawned**, what an editor
  user waits. The probe page is opened right after `initialized`.
* Methods missing from the `initialize` result are "not supported" and
  never sent.
* A result counts once useful: definition points at `note-00001.md`,
  completion has ≥ 10 items, documentSymbol and workspaceSymbol ≥ 1.
  Pending methods are retried round-robin every 20 ms. "First non-empty
  completion" is the first answer with ≥ 1 item.
* Peak RSS of the process and its children: `ps` every 20 ms.
  `phys_footprint` and `phys_footprint_peak`: `footprint -j` just before
  shutdown.
* Each run ends with a clean `shutdown`/`exit`, so mdroots persists its
  cache.
* The broken-link time waits (up to 5 s) for an error on the probe line,
  not for the first diagnostics: mdroots publishes a "not in indexed set"
  hint before its root loads, then the error. Before 0.4.1 the harness
  stopped at the first set; on macOS the error came first, on a faster
  Linux box the hint did.

`bench/compare/run.py` runs 5 rounds per size. Each round runs every config
once, interleaved, after warming the page cache by reading every note:

* **mdroots cold**: `mdroots lsp` on a fresh, empty `MDROOTS_CACHE_DIR`.
* **mdroots warm**: a second process on the same cache dir.
* **zk (no index)**: `.zk/notebook.db*` deleted, then `zk lsp`, which
  indexes before it answers `initialize` (`--init-timeout 400`).
* **`zk index` from scratch / no-op**: db deleted, then
  `zk index --no-input -q` timed twice.
* **zk (indexed)**: `zk lsp` on that index.
* **marksman**: `marksman server`; no persistent state, always cold.

`bench/compare/report.py` turns `results.jsonl` into the tables.

## Results

### 1,000 notes (median [min–max] of 5 runs; times are ms since spawn)

| measure | mdroots cold | mdroots warm | zk (indexed) | zk (no index) | marksman |
|---|---|---|---|---|---|
| `initialize` response | 21 ms [20–27] | 2 ms [2–2] | 49 ms [47–50] | 990 ms [968–993] | 1.75 s [1.74–1.81] |
| first definition (correct target) | 22 ms [20–28] | 3 ms [3–3] | 50 ms [48–52] | 991 ms [970–994] | 1.79 s [1.78–1.85] |
| first non-empty completion | 22 ms [20–28] | 3 ms [3–3] | 65 ms [64–66] | 1.01 s [0.99–1.01] | 1.84 s [1.83–1.90] |
| first full completion (≥10 items) | 104 ms [103–110] | 44 ms [44–45] | 65 ms [64–66] | 1.01 s [0.99–1.01] | 1.84 s [1.83–1.90] |
| first documentSymbol | 22 ms [21–28] | 3 ms [3–4] | not supported | not supported | 1.86 s [1.85–1.92] |
| first workspaceSymbol ("Note 12") | 105 ms [103–111] | 45 ms [45–46] | not supported | not supported | 1.89 s [1.88–1.95] |
| broken-link error on open page | 104 ms [102–110] | 44 ms [44–44] | 53 ms [50–54] | 993 ms [971–995] | 2.15 s [2.14–2.21] |
| diagnostics on probe page (count) | 1 | 1 | 1 | 1 | 1 |
| files with published diagnostics | 1 | 1 | 1 | 1 | 112 |
| peak RSS (sampled 20 ms) | 16 MB [16–16] | 16 MB [16–16] | 35 MB [35–36] | 62 MB [59–62] | 122 MB [122–123] |
| `zk index` from scratch | | | 990 ms [975–1003] | | |
| `zk index` no-op | | | 50 ms [50–52] | | |

### 10,000 notes (median [min–max] of 5 runs; times are ms since spawn)

| measure | mdroots cold | mdroots warm | zk (indexed) | zk (no index) | marksman |
|---|---|---|---|---|---|
| `initialize` response | 22 ms [21–22] | 2 ms [2–2] | 338 ms [337–344] | 76.38 s [75.88–77.56] | 5.36 s [5.27–8.34] |
| first definition (correct target) | 22 ms [22–23] | 3 ms [3–3] | 339 ms [338–346] | 76.38 s [75.88–77.57] | 5.41 s [5.32–8.39] |
| first non-empty completion | 22 ms [22–23] | 3 ms [3–3] | 480 ms [474–489] | 76.54 s [76.03–77.72] | 5.45 s [5.36–8.44] |
| first full completion (≥10 items) | 573 ms [572–598] | 309 ms [288–310] | 480 ms [474–489] | 76.54 s [76.03–77.72] | 5.45 s [5.36–8.44] |
| first documentSymbol | 23 ms [22–23] | 3 ms [3–3] | not supported | not supported | 5.47 s [5.38–8.46] |
| first workspaceSymbol ("Note 12") | 578 ms [576–597] | 313 ms [292–314] | not supported | not supported | 5.59 s [5.50–8.58] |
| broken-link error on open page | 571 ms [570–590] | 307 ms [287–308] | 348 ms [348–355] | 76.39 s [75.89–77.58] | 6.24 s [6.15–9.23] |
| diagnostics on probe page (count) | 1 | 1 | 1 | 1 | 1 |
| files with published diagnostics | 1 | 1 | 1 | 1 | 712/716/730/734 |
| peak RSS (sampled 20 ms) | 63 MB [63–63] | 63 MB [63–63] | 74 MB [74–76] | 126 MB [121–162] | 336 MB [336–336] |
| `zk index` from scratch | | | 76.65 s [74.43–76.97] | | |
| `zk index` no-op | | | 344 ms [336–346] | | |

`report.py` also prints the `phys_footprint` rows; they are empty on Linux
and left out here.

**Capabilities.** mdroots and marksman advertise all four methods. zk
0.15.7 lacks documentSymbol and workspace/symbol in its capabilities.

**Diagnostics.** All three publish exactly one diagnostic on the probe
page, line 23 (`[[missing-probe]]`), at error severity:

* mdroots: "broken link: missing-probe"
* zk: "not found"
* marksman: "Link to non-existent document 'missing-probe'"

marksman also publishes for every file with a broken link: all 112 at 1k.
At 10k (1,015 files) every run shut down before it finished, after 712 to
734 files. mdroots and zk publish for open documents only.

## Reading the numbers

* **Warm mdroots (its design point):** at 10k, `initialize`, definition
  and documentSymbol in 2–3 ms; full completion 309 ms, workspaceSymbol
  313 ms, broken-link diagnostic 307 ms; 63 MB peak RSS. At 1k: full
  completion 44 ms, workspaceSymbol 45 ms, broken-link diagnostic 44 ms;
  16 MB peak RSS.
* **Change since 0.4.1 (`3fecfee` on the EPYC VM, different CPU/kernel):**
  at 10k, warm full completion dropped from 546 ms to 309 ms, warm
  broken-link diagnostic from 490 ms to 307 ms, cold full completion from
  846 ms to 573 ms, and cold broken-link diagnostic from 791 ms to 571 ms.
  At 1k, warm full completion dropped from 69 ms to 44 ms and warm
  broken-link diagnostic from 64 ms to 44 ms. Cold `initialize` is 21–22 ms
  on this btrfs/NVMe host (vs 4 ms on the VM) due to initial SQLite cache
  creation. Cache DB size dropped from 9.4 MB to 2.3 MB at 1k and from
  50 MB to 22.2 MB at 10k (schema v3 lazy chunked FTS5 fill).
* **Indexed zk (EPYC VM) vs warm mdroots (Ryzen):** treat cross-tool
  comparisons as approximate because the two servers ran on different Linux
  hosts. On the 0.4.1 same-machine EPYC run, indexed zk was faster on
  index-dependent measures (at 10k: completion 480 vs 546 ms, diagnostic
  348 vs 490 ms); on the Ryzen host, post-0.4.2 warm mdroots reaches
  309 ms / 307 ms. mdroots uses less memory at both sizes (peak RSS 63 vs
  74 MB at 10k, 16 vs 35 MB at 1k) and wins `initialize`, definition and
  documentSymbol, answered from the open file and the cache before the root
  loads.
* **Cold mdroots vs unindexed zk:** mdroots' notebook-wide results take
  0.57 s at 10k and 104 ms at 1k. `zk index` from scratch takes 77 s at
  10k and 1.0 s at 1k, growing faster than the notebook; `zk lsp` with no
  index blocks `initialize` until done (76 s at 10k).
* **marksman:** slowest to a first useful answer (1.8 s at 1k, 5.4 s at
  10k), since it holds every request until the workspace loads; most
  memory (122 MB at 1k, 336 MB at 10k peak RSS).
* **Against the macOS run** (different machine and OS, so only the shape
  compares): same conclusions — instant open-note answers, sub-second
  notebook-wide answers warm and cold, and lower memory than zk and
  marksman.

## Library and parser microbenchmarks

Measured on the same Ryzen 7 5700X3D host (release build of `a5b1da5`,
median of 3 runs):

* `cargo run --release -p mdroots --example bench_root -- 3000` (in-memory
  workspace, 3,000 synthetic notes): open **99 ms**, diagnostics for 3,000
  files **33 ms** (327 diagnostics), backlinks for 100 files **15 ms**
  (530 backlinks), `line_col` for 3,000 files **11 ms** (57,000 lines).
* `cargo run --release -p mdroots --example bench_root -- 10000` (10,000
  notes): open **320 ms**, diagnostics for 10,000 files **124 ms** (1,048
  diagnostics), backlinks for 100 files **55 ms** (501 backlinks),
  `line_col` for 10,000 files **42 ms** (190,000 lines).
* `cargo run --release -p mdroots-syntax --example parse_bench -- <nb-10k>`
  (10,000 generated notes, 17.8 MB, 50,000 links): **126.4 ms**
  (**141.2 MB/s**).

## Release profile (0.4.1)

0.4.1 builds release binaries with fat LTO, one codegen unit and stripped
symbols. The same source (3fecfee) built with Cargo's default release
profile and with the new one, on the same machine and notebooks: 7 rounds,
alternating which build goes first, each a cold then a warm run. Medians,
[min–max]:

| | default profile | 0.4.1 profile | change |
|---|---|---|---|
| binary size, Linux x86_64 | 9.8 MB | 6.9 MB | −29% |
| binary size, macOS arm64 | 8.4 MB | 5.8 MB | −31% |
| 10k warm full completion | 578 ms [568–639] | 563 ms [549–623] | −3% |
| 10k warm broken-link diagnostic | 521 ms [512–565] | 502 ms [494–550] | −4% |
| 10k cold full completion | 863 ms [842–2293] | 837 ms [827–849] | −3% |
| 10k cold broken-link diagnostic | 804 ms [787–2231] | 782 ms [771–792] | −3% |
| 1k warm full completion | 70.5 ms [68.9–89.5] | 69.3 ms [68.7–70.4] | noise |
| 10k peak RSS | 58.4 MB | 57.7 MB | −1% |

A small, consistent shift at 10k with overlapping ranges; first answers
(2–5 ms) and 1k results do not move. This was a separate session from the
tables above, hence 563 vs 546 ms for the same build.

## Earlier run on macOS (0.2.9)

Apple M4 Max, 16 cores, 64 GB RAM, macOS 27.0.1, APFS; mdroots 0.2.9
(commit 644c8ec), zk 0.15.6, marksman 2026-02-08; same notebooks and
harness. 10k medians of 5 runs; memory is `phys_footprint` at the end of
the run:

| 10,000 notes | mdroots warm | mdroots cold | zk (indexed) | zk (no index) | marksman |
|---|---|---|---|---|---|
| first definition | 9 ms | 23 ms | 203 ms | 124.5 s | 4.65 s |
| first full completion | 422 ms | 2.30 s | 287 ms | 124.6 s | 4.67 s |
| broken-link error | 379 ms | 2.26 s | 215 ms | 124.5 s | 5.23 s |
| phys_footprint | 92 MB | 92 MB | 67 MB | 69 MB | 317 MB |
| `zk index` from scratch | | | 97 s | | |

At 1k: mdroots warm full completion 63 ms, diagnostic 58 ms, 17 MB; zk
(indexed) 40 ms, 33 ms, 25 MB; marksman about 1.0 s, 105 MB. The full
tables are in this file's history. The memory work below cut mdroots to
60 MB at 10k and 14 MB at 1k.

## Memory

A smaller in-memory index after 0.2.10, holding the same data (note text
stays in memory, D9). Same 10k and 1k notebooks, release build of local
main e86c74a:

| | 0.2.10 | after | change |
|---|---|---|---|
| live heap of a `Workspace`, 10k notes | 75.5 MB | 38.0 MB | −50% |
| live heap, 1k notes | 7.5 MB | 3.8 MB | −49% |
| `mdroots lsp` phys_footprint at end, 10k (median of 3) | 92 MB | 60 MB | −35% |
| `mdroots lsp` phys_footprint_peak, 10k | 92 MB | 65 MB | |
| `mdroots lsp` phys_footprint, 1k | 17 MB | 14 MB | |
| peak RSS, 10k | 117 MB | 85 MB | |

Speed, `run.py --runs 3 10k`, medians (0.2.10 in brackets): warm full
completion 411 ms (422), warm broken-link diagnostic 368 ms (379), cold full
completion 2.33 s (2.30), cold diagnostic 2.29 s (2.26). Within noise;
the first cold run on a fresh notebook was again the slow outlier (30.8 s).
mdroots first definition: 11 ms warm and cold. zk (indexed) in the same run:
first definition 207 ms, full completion 290 ms, broken-link diagnostic
218 ms, phys_footprint 56 MB; `zk index` from scratch 109 s. These were the
README's figures until 0.4.1.

**Where the live heap went at 10k** (a counting global allocator over the
public API; the probe is not in the repo):

| | 0.2.10 | after | how |
|---|---|---|---|
| note text | 17.8 MB | 17.8 MB | kept (D9) |
| element vectors | ~19 MB + 6.4 MB spare capacity | 8.6 MB | `Link` 160 → 72 B and `Heading` 120 → 64 B (rare fields in one box, read through accessors), so `Element` 160 → 72 B; vectors shrunk to fit after parsing |
| key index | 12.2 MB | ~2.4 MB | note ids and per-kind hash maps of id lists, instead of a one-element `BTreeSet<String>` per key |
| per-note entries and stored keys | ~8.8 MB | ~5 MB | entries boxed and keyed by id; keys derived from the document when it changes |
| frontmatter | 4.0 MB | 1.8 MB | `fields()` built on demand (`Document::frontmatter_fields`) |
| backlink index | 3.6 MB | 1.0 MB | note ids instead of path strings |

The rest of the gap (38 MB live, 60 MB footprint) is the allocator, SQLite,
thread stacks and the runtime.

**What is left above the 35 MB target at 10k:** note text (17.8 MB) is the
largest part. Dropping it means answering from the DB: derived tables, D9
([ROADMAP §3](../ROADMAP.md#3-deferred-work)). At 1k the target holds
easily.

## Caveats

* **Non-idle machines and different hosts.** The `mdroots` run ran on an
  8-core Ryzen 7 5700X3D Linux desktop with background load (1-minute load
  average 10–19 during the runs). The `zk` and `marksman` columns are from
  the earlier 96-vCPU EPYC dev VM (1-minute load average 2–12). Quote
  medians; maxima are noisy, and cross-tool comparisons are approximate.
* **The first cold run can be an outlier.** In the A/B, the first cold
  10k run took 2.3 s to notebook-wide results (about 0.85 s otherwise);
  in the main run the first cold 1k run took 113 ms (91 ms). On macOS it
  was worse (30.9 s at 10k), probably security daemons scanning the fresh
  notes and cache DB.
* **Where the work dir lives matters.** With `HOME` pointed into the work
  dir, mdroots' root discovery walks above it; under a repo or virtual
  mount it picks lazy mode (2,000 files) and the mdroots columns measure a
  partial root. A first attempt under `~` on this VM did just that;
  these numbers are from `/tmp` (`mode: marker`). See
  [bench/compare](../../bench/compare/README.md).
* **Synthetic notebook.** Uniform, flat (one directory), random link
  targets, no attachments or nested folders. Real notebooks differ.
* **"First result" depends on retries:** about ±20 ms of polling
  granularity, plus time serving the other pending methods in the round.
* **`initialize` time is not "ready" time.** mdroots answers at once and
  loads the root in the background; early answers are partial (completion
  has only the current note, workspaceSymbol is empty, the probe page gets
  a "not in indexed set" hint, not counted as a broken-link error). zk (no
  index) and marksman block `initialize` until loaded. Compare readiness on
  the full completion, workspaceSymbol and diagnostic rows.
* **Completion sizes differ.** mdroots and marksman cap the list at 50
  with `isIncomplete: true`; zk returns all 999 or 9,999 notes, and the
  extra JSON is part of its latency.
* **Feature coverage differs.** zk has no documentSymbol or
  workspaceSymbol. marksman diagnoses the whole workspace up front (more
  work, more memory); mdroots and zk only open files.
* **Persistence differs.** mdroots warm uses its
  [SQLite](https://sqlite.org) cache (2.3 MB at 1k, 22.2 MB at 10k, in the
  work dir; down from 9.4 MB / 50 MB in 0.4.1 via schema v3 lazy chunked
  FTS5 fill); zk indexed uses `.zk/notebook.db` in the notebook; marksman
  keeps nothing. Like-for-like: zk (indexed) vs mdroots warm; zk (no index)
  or `zk index` vs mdroots cold; marksman is always cold.
* **Memory accounting.** Peak RSS, sampled every 20 ms, includes shared
  pages (the binary, shared libraries). marksman is .NET, so its numbers
  include the GC heap and runtime. RSS and macOS `phys_footprint` are
  different measures: don't compare across the two runs.
* **Isolation** ([how](../../bench/compare/README.md#isolation)). `HOME`,
  the XDG dirs and `TMPDIR` point into the work dir; writes outside it
  were not audited on Linux (the macOS run found none).
