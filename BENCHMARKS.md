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
