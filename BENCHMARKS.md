# crqgo benchmarks

Side-by-side measurements of `crqgo` (this fork, release build) against the
system upstream `cargo 1.100.1`, both driving the same `rustc 1.100.1`.
Measured 2026-12-13 on Windows (x86_64-pc-windows-msvc), 12th Gen Intel
i9-12900K, 32 GB RAM. Single run per scenario (expect run-to-run variance);
all builds used a fresh benchmark `CARGO_HOME` and `CARGO_INCREMENTAL=0`.

## Benchmark workspace

A small binary crate (`benchapp`) depending on `serde` (with `derive`),
`serde_json`, and a local path crate `core_lib` with a private helper
function, built in a temporary directory (removed after the run).
Dependency tree: serde, serde_core, serde_derive (+ proc-macro2, quote,
syn, unicode-ident), serde_json (+ itoa, memchr, zmij).

Results (`target/` size measured as the sum of file lengths; hardlinked
files are counted once per path, so this measures apparent footprint):

| Scenario | upstream cargo | crqgo | Notes |
| --- | ---: | ---: | --- |
| Clean build, wall time | 4.62 s | 5.47 s | crqgo pays dedup hashing/index writes on cold builds |
| Clean build, `target/` size | 56.96 MB | 56.70 MB | dedup is cross-workspace; single-workspace footprint is similar |
| Second identical workspace (CAS) | — | 4.26 s, **10 units restored from cache** | `trim-paths = "object"` pair; proc-macros and local crates still compile |
| Ephemeral build (`--ephemeral`), wall time | — | 4.36 s | full compile, intermediates deleted at exit |
| Ephemeral build, `target/` size | — | **2.8 MB** (vs 56.7 MB) | ~95% smaller: only final artifacts + lock files remain |
| Private-edit `cargo check`, wall time | 0.28 s | 0.33 s | micro-benchmark; fixed overhead dominates at this size |
| Private-edit `cargo check`, units checked | 2 (`core_lib`, `benchapp`) | 1 (`core_lib` only) | early cutoff: `benchapp` check unit replays without rustc |

## Reading the numbers

- **Cold builds are slightly slower with crqgo** (~18% here): every
  non-local unit is hashed (blake3) and indexed into shared storage on the
  post-finish path. The payoff appears on the *next* workspace with the
  same dependencies: 10 of the registry units were restored without
  invoking rustc (the remaining time is proc-macros, which are never
  restored, plus the local crates).
- **Ephemeral mode is the footprint win**: `target/` drops from ~57 MB to
  2.8 MB because the entire intermediate build directory (objects,
  fingerprints, incremental sessions) is deleted on exit. Final binaries
  remain in `target/debug/`.
- **Early cutoff** shows up as fewer units checked after a private edit
  (1 vs 2 here). On larger dependency graphs the avoided downstream
  `rustc` invocations dominate the fixed overheads and the wall-time
  difference grows; the integration suite in
  `tests/testsuite/early_cutoff.rs` covers the cascading cases.
- CAS restore requires `trim-paths = "object"` (or `"all"`) in the
  profile for cross-workspace hits; without it, cache keys include the
  workspace root and hits are restricted to the same workspace. Note
  upstream cargo 1.100.1 rejects `trim-paths` in manifests (it was
  stabilized later), so the CAS pair above is crqgo-only.

## Large workspace (24-crate chain + serde_json)

A 24-crate linear/diamond chain of local libraries under a binary app
(plus the serde_json registry subtree), same machine/toolchain as above,
each binary measured on its own identical copy:

| Scenario | upstream cargo | crqgo | Notes |
| --- | ---: | ---: | --- |
| Clean build, wall time | 4.28 s | 4.95 s | crqgo cold-build overhead (CAS indexing, fine-grain locks) |
| Clean build, `target/` size | 34.15 MB | 34.12 MB | local crates are not CAS-deduped |
| Private edit in deepest crate, `cargo check` | 3.15 s, **25 units checked** | 3.42 s, **1 unit checked** | early cutoff replays 24 downstream check units without rustc; wall time is comparable at this size because fixed planning/replay overhead dominates |

The private-edit row is the early-cutoff effect in miniature: upstream
rechecks the whole chain above `lib0`; crqgo rechecks only `lib0` itself.
At this graph size the avoided rustc invocations are offset by
crqgo's planning/replay overhead, so wall time is a wash — the
units-checked count is the direct measure of avoided compiler work,
and it grows with graph depth on real codebases.

## P0+P1 refresh (49f476426, 2026-12-13)

After the four perf commits (`b750b307f` lazy CAS keys / fused
affected-set / skip replay+ephemeral dedup; `9019e65d7` parse-once
fingerprint cache / O(N) cutoff fixpoint / single-pass .rmeta masking;
`bc3167f23` ready-heap / freshness priorities; `49f476426` ephemeral
exit walks / stamp-trusted restore / storage FS-churn cuts), the same
scenarios were re-measured on the same machine (12th Gen Intel
i9-12900K, 32 GB RAM, Windows x86_64-pc-windows-msvc). The original
bench workspaces/scripts were not retained in the repo, so minimal
equivalents were reconstructed in `%TEMP%\crqgo-bench` from the
descriptions above: `benchapp` (serde derive + serde_json +
`core_lib` with a private `helper()`) and a 24-crate linear chain
`lib1`..`lib24` under `chainapp` (+ serde_json). Resolved versions
drifted (serde 1.0.230, serde_json 1.0.157 vs the original run's
lockfile), so absolute times are not directly comparable to the
pre-P0/P1 table above; deltas vs the same-session upstream baseline
below are the comparable quantity. Each scenario: 3 repetitions,
median reported (spread = slowest − fastest). Fresh seeded
`CARGO_HOME` per rep (registry copied from the user cache, CAS
storage empty, `CARGO_INCREMENTAL=0`); the CAS pair shares one
`CARGO_HOME` across its two builds. crqgo itself needs
`cargo +nightly` to build (stable rejects the user's `trim-paths`
config); the release binary is `cargo 1.102.0 (49f476426,
crqgo by Crqptx)` driving nightly `rustc 1.102.0-nightly
(ac8310ba6 2026-11-09)`. The same-session upstream baseline is
nightly cargo (`rustup run nightly cargo`, same rustc) — stable
cargo 1.100.1 cannot run here at all (it rejects the global
`trim-paths = "object"` config), which is exactly why the original
table's upstream column is kept above as the historical baseline.

| Scenario | before P0/P1 (doc) | after P0+P1, crqgo (median of 3) | same-session nightly upstream (median of 3) | Verdict |
| --- | ---: | ---: | ---: | --- |
| Small clean build, wall | 5.47 s (vs 4.62 s upstream, +18%) | 7.45 s (7.39–7.66) | 6.68 s (6.67–6.82) | tax ≈ **+12%** (was +18%) — improved but not gone; faster deps (newer serde) inflate both sides |
| Small clean build, `target/` size | 56.70 MB | crqgo 56.51 MB | upstream nightly 42.87 MB | crqgo keeps **full debuginfo** where nightly upstream's profile line reads "unoptimized + debuginfo" — footprint parity claim no longer holds vs nightly; vs the original 1.100.1 baseline (56.96 MB) it is unchanged |
| Second identical workspace (CAS) | 4.26 s, 10 units restored | 5.96 s (5.73–5.98), **3 units restored** (unicode-ident, memchr, itoa) | — | **fewer restores, by design**: serde/serde_core/serde_json/syn/zmij compile instead of restoring because each transitively depends on a build script (see below); still ~20% faster than a cold crqgo build |
| Ephemeral build, wall | 4.36 s (≈ cold 5.47 s) | 7.36 s (7.22–7.59) vs cold 7.45 s | — | **below full build**: median ephemeral (7.36 s) < median cold (7.45 s), and every rep overlapped; direction confirmed, magnitude ~1% — within noise, treat as parity-to-slight-win |
| Ephemeral build, `target/` size | 2.8 MB | 2.74 MB (vs 56.5 MB full) | — | unchanged (~95% smaller) |
| Small private-edit `cargo check`, wall | 0.33 s (upstream 0.28 s) | 0.38 s (0.36–0.40), **1 unit** | 0.35 s (0.33–0.35), 2 units | units confirmed (1 vs 2); wall still slightly behind (fixed planning overhead) — unchanged within noise |
| 24-crate clean build, wall | 4.95 s (vs 4.28 s upstream) | 4.58 s (4.58–5.45) | 4.10 s (4.05–4.46) | tax ≈ **+12%** (was +16%) — improved |
| 24-crate `target/` size | 34.12 MB | 33.52 MB (upstream nightly 24.14 MB) | — | same full-debuginfo caveat as small workspace |
| 24-crate private-edit `cargo check`, wall | 3.42 s, 1 unit (upstream 3.15 s, 25 units — wash) | 3.44 s (3.36–3.48), **1 unit** | 2.19 s (2.14–2.54), 25 units | **hypothesis refuted**: still 1 unit (cutoff works), but wall is **not** a win — crqgo median 3.44 s vs upstream 2.19 s (+57%). Planning/replay overhead still dominates at this graph size; P0/P1 did not close it. (Vs the *original* doc's upstream 3.15 s it is +9% — still no win.) |

Reading the refresh:

- **Cold-build tax down but not eliminated.** Vs the same-session
  nightly upstream the tax is ~+12% on both workspaces (was +18% /
  +16% vs cargo 1.100.1). Absolute crqgo times rose because the
  resolved serde stack is newer/heavier; do not compare the
  before/after absolutes directly.
- **24-crate wall win: refuted.** Early cutoff still cuts 25 units
  to 1, exactly as before, but the wall time did not flip to a win —
  it remains behind upstream, and further behind the faster nightly
  upstream baseline. The hypothesis that P0+P1 would make it "win
  outright" is not supported by these runs.
- **Ephemeral wall: directionally below full build** (median
  7.36 s vs 7.45 s cold; all three ephemeral reps inside the cold
  reps' range) — consistent with the P1 ephemeral-walk/dedup-skip
  work, but the margin is ~1%, i.e. within run-to-run noise. Call it
  parity with a slight edge, not a confirmed win.
- **CAS restore at 3 units** (was 10) — explained, not a regression
  bug. `should_restore_from_cas` (`src/compiler/mod.rs:1044`) rejects
  build-script-affected units; affectedness is computed at
  `src/compiler/build_runner/compilation_files.rs:1068-1073` as
  "is, or transitively depends on, a build-script run/compile". Every
  missed unit (serde, serde_core, serde_json, syn, zmij) transitively
  depends on a build script; only itoa/memchr/unicode-ident are
  build-script-free leaves, and they are exactly the three restored.
  The gate is deliberate (2699c199f). A pinned-lockfile follow-up at
  0e5e76c33 still restored only 3 units, which rules out registry/
  lockfile drift and P0 lazy-key misses as causes. Removing the gate
  outright would be unsafe: the CAS key captures build-script
  source/config (path packages via package fingerprint, compile flags
  via dep keys) but not run-time env vars, external files, git state,
  or `OUT_DIR` outputs, and lookup happens at planning/enqueue time
  before a rerun script executes. A safe expansion would need to
  hash build-script run outputs into the key (after the run job
  finishes, moving lookup to job-run time) and bump `CAS_KEY_VERSION`.

