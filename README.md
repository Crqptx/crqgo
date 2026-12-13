# Cargo

Cargo downloads your Rust project’s dependencies and compiles your project.

**To start using Cargo**, learn more at [The Cargo Book].

**To start developing Cargo itself**, read the [Cargo Contributor Guide].

[The Cargo Book]: https://doc.rust-lang.org/cargo/
[Cargo Contributor Guide]: https://rust-lang.github.io/cargo/contrib/

> The Cargo binary distributed through with Rust is maintained by the Cargo
> team for use by the wider ecosystem.
> For all other uses of this crate (as a binary or library) this is maintained
> by the Cargo team, primarily for use by Cargo and not intended for external
> use (except as a transitive dependency). This crate may make major changes to
> its APIs.


## crqgo (Crqptx fork)

This repository is `crqgo`, a fork of Cargo by Justin (@Crqptx) focused on
build speed, smarter rebuilds, and minimal disk footprint. `crqgo --version`
reports `cargo 1.102.0 (...) (crqgo by Crqptx)` — the leading `cargo <semver>`
token is unchanged for rustc/rustup compatibility.

Core improvements over upstream Cargo:

* **Cross-project content-addressed build cache (CAS restore).** Non-local
  units are stored in a shared content-addressed storage under
  `~/.cargo/storage/v1` (blake3 objects, reflink/hardlink dedup). A
  deterministic input key (rustc version, package + checksum, features,
  profile, mode, canonicalized flags, recursive dep keys) indexes each
  unit's outputs plus its translated dep-info and cached diagnostics, so a
  second workspace sharing `CARGO_HOME` can restore registry dependencies
  **without invoking rustc** — as long as `trim-paths` covers dependencies
  (see below); otherwise hits are restricted to the same workspace.
  Deduplication runs as post-finish work so it never blocks dependents.
* **`.rmeta` early cutoff.** Downstream fingerprints hash a dependency's
  masked `.rmeta` API hash instead of its full rebuild fingerprint. Private
  edits in an upstream crate therefore leave downstream libraries fresh.
  Linking units (binaries, tests, dylibs, proc-macros) never cut off, so
  final binaries always relink with current dep objects. Eligibility is
  decided by a fixpoint over the unit graph, and the final comparison
  happens at a runtime gate once deps have finished.
* **Critical-path scheduling.** The job queue prioritizes units by
  critical-path weight (longest weighted dependent chain) with
  differentiated costs (build scripts and proc-macros highest).
* **Ephemeral builds.** `--ephemeral` / `build.ephemeral` builds in a
  unique per-invocation directory under `~/.cargo/tmp` that is deleted on
  exit; only final artifacts remain in `target/`.
* **Thin-target pruning.** `--thin` / `build.thin` (default `true`) prunes
  intermediate `.d` files (and un-uplifted auxiliary files of root units)
  after linking and dedup; freshness tracking is unaffected.
* **Default-on engine upgrades.** Fine-grain per-unit locking,
  checksum-based freshness (`build.fingerprint = "content"`, nightly
  rustc only), shared object storage, and fingerprint-touch on use are all
  enabled by default on every channel. Opt out per-feature with
  `-Z<flag>=no` or `<flag> = false` in the `[unstable]` table.
* **Automatic GC.** Daily auto-GC now also bounds shared storage
  (30-day default) and sweeps orphaned unit directories in the active
  build directory (14-day default, based on fingerprint last-use times).

New configuration:

```toml
# ~/.cargo/config.toml
[build]
ephemeral = false            # default false; --ephemeral enables per-invocation
thin = true                  # default true
fingerprint = "content"      # optional; needs a nightly rustc for checksums

[profile.dev]
trim-paths = "object"        # recommended: enables cross-workspace CAS hits

[cache.global-clean]
max-shared-storage-age = "30 days"
max-build-dir-age = "14 days"
```

### CLI output

When invoked as `crqgo` (detected from the executable name, or forced with
`CRQGO_UI=1`), help and version output are branded; invoked as `cargo`,
output is byte-identical to upstream:

```
$ crqgo --help
crqgo — High-speed, zero-bloat Rust build engine (CAS cache, early cutoff, ephemeral builds)

Usage: crqgo [OPTIONS] [COMMAND]
       crqgo [OPTIONS] -Zscript <MANIFEST_RS> [ARGS]...
...
    cache       Inspect and garbage-collect the shared CAS cache
...
```

Builds use distinct status verbs — `Restoring` (bright cyan) for CAS
restores, `Cutoff` (dimmed, `-v` only) for early-cutoff replays, and a
`· N restored` suffix on the progress bar — and the `Finished` line carries
a conditional receipt (counts and footprints appear only when active):

```
   Compiling lib_b v0.1.0 (/home/you/proj/lib_b)
   Restoring serde v1.0.230
     Cutoff lib_a v0.1.0 (/home/you/proj/lib_a)
    Finished `dev` profile [unoptimized + full debuginfo] target(s) in 3.42s (28 restored from cache, 12 cut off)
```

Ephemeral builds always report in the Finished receipt
(`(ephemeral)`, or `(target 1.6MiB, ephemeral)` under `-v` when the size
is walked); verbose builds with `--thin` explicitly
enabled (or under the branded UI) report `(target …, thin-pruned)`.
`--message-format=json`, `--quiet`, non-TTY pipes, and `NO_COLOR` are
unaffected: all branding stays on stderr, stdout JSON is unchanged, and
`cargo`-named invocations keep the legacy rendering.

### `crqgo cache`

```
$ crqgo cache
Shared object storage (~/.cargo/storage/v1)
  Objects:          4182 files (212.4MiB on disk, 61.0MiB referenced by live builds)
  Index entries:    1204 keys
  Build manifests:  38
Workspace target/ (/home/you/proj/target)
  Size:             1.4GiB (build/ 1.2GiB, incremental/ 180.0MiB, artifacts 24.0MiB)
  Stale units:      57 unit dirs older than 14 days (312.0MiB reclaimable)
Engine (crqgo defaults)
  CAS restore:      on     Ephemeral: off     Thin pruning: on
  Fine-grain locks: on     Checksum freshness: on

Run `crqgo cache gc` to reclaim space (30d storage / 14d build-dir defaults).
```

`crqgo cache gc` garbage-collects shared storage and stale build
directories, supporting `--dry-run`, `--max-shared-storage-age`, and
`--max-build-dir-age` (defaults: 30 days / 14 days, honoring
`cache.global-clean` config). It intentionally leaves the download cache
to `cargo clean gc`.

See [BENCHMARKS.md](BENCHMARKS.md) for side-by-side measurements against
upstream Cargo (clean build, CAS restore, ephemeral footprint, and
private-edit incremental check).

## Compiling from Source

### Requirements

Cargo requires the following tools and packages to build:

* `cargo` and `rustc`
* A C compiler [for your platform](https://github.com/rust-lang/cc-rs#compile-time-requirements)
* `git` (to clone this repository)

**Other requirements:**

The following are optional based on your platform and needs.

* `pkg-config` — This is used to help locate system packages, such as `libssl` headers/libraries. This may not be required in all cases, such as using vendored OpenSSL, or on Windows.
* OpenSSL — Only needed on Unix-like systems and only if the `vendored-openssl` Cargo feature is not used.

  This requires the development headers, which can be obtained from the `libssl-dev` package on Ubuntu or `openssl-devel` with apk or yum or the `openssl` package from Homebrew on macOS.

  If using the `vendored-openssl` Cargo feature, then a static copy of OpenSSL will be built from source instead of using the system OpenSSL.
  This may require additional tools such as `perl` and `make`.

  On macOS, common installation directories from Homebrew, MacPorts, or pkgsrc will be checked. Otherwise it will fall back to `pkg-config`.

  On Windows, the system-provided Schannel will be used instead.

  LibreSSL is also supported.

**Optional system libraries:**

The build will automatically use vendored versions of the following libraries. However, if they are provided by the system and can be found with `pkg-config`, then the system libraries will be used instead:

* [`libcurl`](https://curl.se/libcurl/) — Used for network transfers.
* [`libgit2`](https://libgit2.org/) — Used for fetching git dependencies.
* [`libssh2`](https://www.libssh2.org/) — Used for SSH access to git repositories.
* [`libz`](https://zlib.net/) (AKA zlib) — Used by the above C libraries for data compression. (Rust code uses [`zlib-rs`](https://github.com/trifectatechfoundation/zlib-rs) instead.)

It is recommended to use the vendored versions as they are the versions that are tested to work with Cargo.

### Compiling

First, you'll want to check out this repository

```
git clone https://github.com/rust-lang/cargo.git
cd cargo
```

With `cargo` already installed, you can simply run:

```
cargo build --release
```

## Adding new subcommands to Cargo

Cargo is designed to be extensible with new subcommands without having to modify
Cargo itself. See [the Wiki page][third-party-subcommands] for more details and
a list of known community-developed subcommands.

[third-party-subcommands]: https://github.com/rust-lang/cargo/wiki/Third-party-cargo-subcommands


## Releases

Cargo releases coincide with Rust releases.
High level release notes are available as part of [Rust's release notes][rel].
Detailed release notes are available in the [changelog].

[rel]: https://github.com/rust-lang/rust/blob/master/RELEASES.md
[changelog]: https://doc.rust-lang.org/nightly/cargo/CHANGELOG.html

## Reporting issues

Found a bug? We'd love to know about it!

Please report all issues on the GitHub [issue tracker][issues].

[issues]: https://github.com/rust-lang/cargo/issues

## Contributing

See the **[Cargo Contributor Guide]** for a complete introduction
to contributing to Cargo.

Code documentation: <https://doc.rust-lang.org/nightly/nightly-rustc/cargo/>

## License

Cargo is primarily distributed under the terms of both the MIT license
and the Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Third party software

This product includes software developed by the OpenSSL Project
for use in the OpenSSL Toolkit (https://www.openssl.org/).

In binary form, this product includes software that is licensed under the
terms of the GNU General Public License, version 2, with a linking exception,
which can be obtained from the [upstream repository][1].

See [LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY) for details.

[1]: https://github.com/libgit2/libgit2

