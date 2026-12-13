//! Tracks changes to determine if something needs to be recompiled.
//!
//! This module implements change-tracking so that Cargo can know whether or
//! not something needs to be recompiled. A Cargo [`Unit`] can be either "dirty"
//! (needs to be recompiled) or "fresh" (it does not need to be recompiled).
//!
//! ## Mechanisms affecting freshness
//!
//! There are several mechanisms that influence a Unit's freshness:
//!
//! - The [`Fingerprint`] is a hash, saved to the filesystem in the Unit's
//!   `fingerprint` directory, that tracks information about the Unit. If the
//!   fingerprint is missing (such as the first time the unit is being
//!   compiled), then the unit is dirty. If any of the fingerprint fields
//!   change (like the name of the source file), then the Unit is considered
//!   dirty.
//!
//!   The `Fingerprint` also tracks the fingerprints of all its dependencies,
//!   so a change in a dependency will propagate the "dirty" status up.
//!
//! - Filesystem mtime tracking is also used to check if a unit is dirty.
//!   See the section below on "Mtime comparison" for more details. There
//!   are essentially two parts to mtime tracking:
//!
//!   1. The mtime of a Unit's invocation timestamp is compared to the
//!      invocation timestamps of all its dependencies (see
//!      [`check_filesystem`]). If any output is missing, or the unit's
//!      timestamp is older than a dependency's, then the unit is dirty.
//!   2. The mtime of a Unit's source files is compared to the mtime of its
//!      dep-info file in the fingerprint directory (see [`find_stale_file`]).
//!      The dep-info file is used as an anchor to know when the last build of
//!      the unit was done. See the "dep-info files" section below for more
//!      details. If any input files are missing, or are newer than the
//!      dep-info, then the unit is dirty.
//!
//!  - Alternatively if you're using the unstable feature `checksum-freshness`
//!    mtimes are ignored entirely in favor of comparing first the file size, and
//!    then the checksum with a known prior value emitted by rustc. Only nightly
//!    rustc will emit the needed metadata at the time of writing. This is dependent
//!    on the unstable feature `-Z checksum-hash-algorithm`.
//!
//! Note: Fingerprinting is not a perfect solution. Filesystem mtime tracking
//! is notoriously imprecise and problematic. Only a small part of the
//! environment is captured. This is a balance of performance, simplicity, and
//! completeness. Sandboxing, hashing file contents, tracking every file
//! access, environment variable, and network operation would ensure more
//! reliable and reproducible builds at the cost of being complex, slow, and
//! platform-dependent.
//!
//! ## Fingerprints and [`UnitHash`]s
//!
//! [`Metadata`] tracks several [`UnitHash`]s, including
//! [`Metadata::unit_id`], [`Metadata::c_metadata`], and [`Metadata::c_extra_filename`].
//! See its documentation for more details.
//!
//! NOTE: Not all output files are isolated via filename hashes (like dylibs).
//! The fingerprint directory uses a hash, but sometimes units share the same
//! fingerprint directory (when they don't have Metadata) so care should be
//! taken to handle this!
//!
//! Fingerprints and [`UnitHash`]s are similar, and track some of the same things.
//! [`UnitHash`]s contains information that is required to keep Units separate.
//! The Fingerprint includes additional information that should cause a
//! recompile, but it is desired to reuse the same filenames. A comparison
//! of what is tracked:
//!
//! Value                                      | Fingerprint | `Metadata::unit_id` [^8] | `Metadata::c_metadata`
//! -------------------------------------------|-------------|--------------------------|-----------------------
//! rustc                                      | ✓           | ✓                        | ✓
//! [`Profile`]                                | ✓           | ✓                        | ✓
//! `cargo rustc` extra args                   | ✓           | ✓[^7]                    |
//! [`CompileMode`]                            | ✓           | ✓                        | ✓
//! Target Name                                | ✓           | ✓                        | ✓
//! `TargetKind` (bin/lib/etc.)                | ✓           | ✓                        | ✓
//! Enabled Features                           | ✓           | ✓                        | ✓
//! Declared Features                          |             |                          |[^10]
//! Immediate dependency’s hashes              | ✓[^1]       | ✓                        | ✓
//! [`CompileKind`] (host/target)              | ✓           | ✓                        | ✓
//! `__CARGO_DEFAULT_LIB_METADATA`[^4]         |             | ✓                        | ✓
//! `__CARGO_RUSTC_BOOTSTRAP_WS_REMAP`[^2]     | ✓           |                          |
//! `package_id`                               |             | ✓                        | ✓
//! Target src path relative to ws[^9]         | ✓           |                          |
//! Target flags (test/bench/for_host/edition) | ✓           |                          |
//! -C incremental=… flag                      | ✓           |                          |
//! mtime of sources                           | ✓[^3]       |                          |
//! RUSTFLAGS/RUSTDOCFLAGS                     | ✓[^7]       | ✓[^7]                    |
//! [`Lto`] flags                              | ✓           | ✓                        | ✓
//! config settings[^5]                        | ✓           |                          |
//! `is_std`                                   |             | ✓                        | ✓
//! `[lints]` table[^6]                        | ✓           |                          |
//! `[lints.rust.unexpected_cfgs.check-cfg]`   | ✓           |                          |
//! `--extern priv:`                           | ✓           |                          |
//!
//! [^1]: Bin dependencies are not included.
//!
//! [^2]: `__CARGO_RUSTC_BOOTSTRAP_WS_REMAP` is set by rustc bootstrap
//!       to customize remap-path-prefix
//!
//! [^3]: See below for details on mtime tracking.
//!
//! [^4]: `__CARGO_DEFAULT_LIB_METADATA` is set by rustbuild to embed the
//!        release channel (bootstrap/stable/beta/nightly) in libstd.
//!
//! [^5]: Config settings that are not otherwise captured anywhere else.
//!       Currently, this is only `doc.extern-map`.
//!
//! [^6]: Via [`Manifest::lint_rustflags`][crate::workspace::Manifest::lint_rustflags]
//!
//! [^7]: extra-flags and RUSTFLAGS are conditionally excluded when `--remap-path-prefix` is
//!       present to avoid breaking build reproducibility while we wait for trim-paths
//!
//! [^8]: including `-Cextra-filename`
//!
//! [^9]: Absolute source paths, for example registry deps,
//!       are hashed after remapping when `trim-paths` is enabled.
//!
//! [^10]: Declared (but not enabled) features are recorded in the fingerprint
//!        JSON for diagnostics only; they do not affect the fingerprint hash.
//!
//! When deciding what should go in the Metadata vs the Fingerprint, consider
//! that some files (like dylibs) do not have a hash in their filename. Their
//! unit directory still changes when switching features. Fields that are only in
//! Metadata generally aren't relevant to the fingerprint because they
//! fundamentally change the output (like target vs host changes the directory
//! where it is emitted).
//!
//! ## Fingerprint files
//!
//! Fingerprint information is stored in the
//! `<build-dir>/[<target>/]<profile>/build/<package>/<hash>/fingerprint/`
//! directory. Each fingerprint directory contains:
//!
//! - A file with a 16 hex-digit hash. This is the Fingerprint hash, used for
//!   quick loading and comparison.
//! - A `.json` file that contains details about the Fingerprint. This is only
//!   used to log details about *why* a fingerprint is considered dirty.
//!   `CARGO_LOG=cargo::compiler::fingerprint=trace cargo build` can be
//!   used to display this log information.
//! - A "dep-info" file which is a translation of rustc's `*.d` dep-info files
//!   to a Cargo-specific format that tweaks file names and is optimized for
//!   reading quickly.
//! - A `.timestamp` file whose filesystem mtime is updated every time
//!   the Unit is built. This captures when the build starts, to track
//!   when units were built and detect files changed during the build.
//!   See below for more details.
//!
//! Note that some units are a little different. A Unit for *running* a build
//! script or for `rustdoc` does not have a dep-info file (it's not
//! applicable).
//!
//! ## Fingerprint calculation
//!
//! After the list of Units has been calculated, the Units are added to the
//! [`JobQueue`]. As each one is added, the fingerprint is calculated, and the
//! dirty/fresh status is recorded. A closure is used to update the fingerprint
//! on-disk when the Unit successfully finishes. The closure will recompute the
//! Fingerprint based on the updated information. If the Unit fails to compile,
//! the fingerprint is not updated.
//!
//! Fingerprints are cached in the [`BuildRunner`]. This makes computing
//! Fingerprints faster, but also is necessary for properly updating
//! dependency information. Since a Fingerprint includes the Fingerprints of
//! all dependencies, when it is updated, by using `Arc` clones, it
//! automatically picks up the updates to its dependencies.
//!
//! ### dep-info files
//!
//! Cargo has several kinds of "dep info" files:
//!
//! * dep-info files generated by `rustc`.
//! * Fingerprint dep-info files translated from the first one.
//! * dep-info for external build system integration.
//! * Unstable `-Zbinary-dep-depinfo`.
//!
//! #### `rustc` dep-info files
//!
//! Cargo passes the `--emit=dep-info` flag to `rustc` so that `rustc` will
//! generate a "dep info" file (with the `.d` extension). This is a
//! Makefile-like syntax that includes all of the source files used to build
//! the crate. This file is used by Cargo to know which files to check to see
//! if the crate will need to be rebuilt. Example:
//!
//! ```makefile
//! /path/to/target/debug/build/foo/b6219d178925203d/out/foo: src/bin/main.rs src/bin/foo/cli.rs # … etc.
//! ```
//!
//! #### Fingerprint dep-info files
//!
//! After `rustc` exits successfully, Cargo will read the first kind of dep
//! info file and translate it into a binary format that is stored in the
//! fingerprint directory ([`translate_dep_info`]).
//!
//! These are used to quickly scan for any changed files. The mtime of the
//! fingerprint dep-info file itself is used as the reference for comparing the
//! source files to determine if any of the source files have been modified
//! (see [below](#mtime-comparison) for more detail).
//!
//! Note that Cargo parses the special `# env-var:...` comments in dep-info
//! files to learn about environment variables that the rustc compile depends on.
//! Cargo then later uses this to trigger a recompile if a referenced env var
//! changes (even if the source didn't change).
//! This also includes env vars generated from Cargo metadata like `CARGO_PKG_DESCRIPTION`.
//! (See [`crate::workspace::manifest::ManifestMetadata`]
//!
//! #### dep-info files for build system integration.
//!
//! There is also a third dep-info file. Cargo will extend the file created by
//! rustc with some additional information and saves this into the output
//! directory. This is intended for build system integration. See the
//! [`output_depinfo`] function for more detail.
//!
//! #### -Zbinary-dep-depinfo
//!
//! `rustc` has an experimental flag `-Zbinary-dep-depinfo`. This causes
//! `rustc` to include binary files (like rlibs) in the dep-info file. This is
//! primarily to support rustc development, so that Cargo can check the
//! implicit dependency to the standard library (which lives in the sysroot).
//! We want Cargo to recompile whenever the standard library rlib/dylibs
//! change, and this is a generic mechanism to make that work.
//!
//! ### Mtime comparison
//!
//! The use of modification timestamps is the most common way a unit will be
//! determined to be dirty or fresh between builds. There are many subtle
//! issues and edge cases with mtime comparisons. This gives a high-level
//! overview, but you'll need to read the code for the gritty details. Mtime
//! handling is different for different unit kinds. The different styles are
//! driven by the [`Fingerprint::local`] field, which is set based on the unit
//! kind.
//!
//! The status of whether or not the mtime is "stale" or "up-to-date" is
//! stored in [`Fingerprint::fs_status`].
//!
//! All units compare their invocation timestamp with those of their dependencies.
//! If any output file is missing, then the unit is stale.
//! If any dependency is newer, the unit is stale.
//!
//! #### Normal package mtime handling
//!
//! [`LocalFingerprint::CheckDepInfo`] is used for checking the mtime of
//! packages. It compares the mtime of the input files (the source files) to
//! the mtime of the dep-info file (which is written last after a build is
//! finished). If the dep-info is missing, the unit is stale (it has never
//! been built). The list of input files comes from the dep-info file. See the
//! section above for details on dep-info files.
//!
//! Also note that although registry and git packages use [`CheckDepInfo`], none
//! of their source files are included in the dep-info (see
//! [`translate_dep_info`]), so for those kinds no mtime checking is done
//! (unless `-Zbinary-dep-depinfo` is used). Repository and git packages are
//! static, so there is no need to check anything.
//!
//! When a build is complete, the mtime of the dep-info file in the
//! fingerprint directory is modified to rewind it to the time when the build
//! started. This is done by creating a `.timestamp` file when the
//! build starts to capture the start time. The mtime is rewound to the start
//! to handle the case where the user modifies a source file while a build is
//! running. Cargo can't know whether or not the file was included in the
//! build, so it takes a conservative approach of assuming the file was *not*
//! included, and it should be rebuilt during the next build.
//!
//! #### Rustdoc mtime handling
//!
//! Rustdoc does not emit a dep-info file, so Cargo currently has a relatively
//! simple system for detecting rebuilds. [`LocalFingerprint::Precalculated`] is
//! used for rustdoc units. For registry packages, this is the package
//! version. For git packages, it is the git hash. For path packages, it is
//! a string of the mtime of the newest file in the package.
//!
//! There are some known bugs with how this works, so it should be improved at
//! some point.
//!
//! #### Build script mtime handling
//!
//! Build script mtime handling runs in different modes. There is the "old
//! style" where the build script does not emit any `rerun-if` directives. In
//! this mode, Cargo will use [`LocalFingerprint::Precalculated`]. See the
//! "rustdoc" section above how it works.
//!
//! In the new-style, each `rerun-if` directive is translated to the
//! corresponding [`LocalFingerprint`] variant. The [`RerunIfChanged`] variant
//! compares the mtime of the given filenames against the mtime of the
//! `run/stdout` file.
//!
//! Similar to normal units, the build script `run/stdout` file mtime is rewound
//! to the time just before the build script is executed to handle mid-build
//! modifications.
//!
//! ## Considerations for inclusion in a fingerprint
//!
//! Over time we've realized a few items which historically were included in
//! fingerprint hashings should not actually be included. Examples are:
//!
//! * Modification time values. We strive to never include a modification time
//!   inside a `Fingerprint` to get hashed into an actual value. While
//!   theoretically fine to do, in practice this causes issues with common
//!   applications like Docker. Docker, after a layer is built, will zero out
//!   the nanosecond part of all filesystem modification times. This means that
//!   the actual modification time is different for all build artifacts, which
//!   if we tracked the actual values of modification times would cause
//!   unnecessary recompiles. To fix this we instead only track paths which are
//!   relevant. These paths are checked dynamically to see if they're up to
//!   date, and the modification time doesn't make its way into the fingerprint
//!   hash.
//!
//! * Absolute path names. We strive to maintain a property where if you rename
//!   a project directory Cargo will continue to preserve all build artifacts
//!   and reuse the cache. This means that we can't ever hash an absolute path
//!   name. Instead we always hash relative path names and the "root" is passed
//!   in at runtime dynamically. Some of this is best effort, but the general
//!   idea is that we assume all accesses within a crate stay within that
//!   crate.
//!
//! These are pretty tricky to test for unfortunately, but we should have a good
//! test suite nowadays and lord knows Cargo gets enough testing in the wild!
//!
//! ## Build scripts
//!
//! The *running* of a build script ([`CompileMode::RunCustomBuild`]) is treated
//! significantly different than all other Unit kinds. It has its own function
//! for calculating the Fingerprint ([`calculate_run_custom_build`]) and has some
//! unique considerations. It does not track the same information as a normal
//! Unit. The information tracked depends on the `rerun-if-changed` and
//! `rerun-if-env-changed` statements produced by the build script. If the
//! script does not emit either of these statements, the Fingerprint runs in
//! "old style" mode where an mtime change of *any* file in the package will
//! cause the build script to be re-run. Otherwise, the fingerprint *only*
//! tracks the individual "rerun-if" items listed by the build script.
//!
//! The "rerun-if" statements from a *previous* build are stored in the build
//! script's run unit directory in `run/stdout`. Cargo parses this file when
//! the Unit for that build script is prepared for the [`JobQueue`]. The
//! Fingerprint code can then use that information to compute the Fingerprint
//! and compare against the old fingerprint hash.
//!
//! Care must be taken with build script Fingerprints because the
//! [`Fingerprint::local`] value may be changed after the build script runs
//! (such as if the build script adds or removes "rerun-if" items).
//!
//! Another complication is if a build script is overridden. In that case, the
//! fingerprint is the hash of the output of the override.
//!
//! ## Special considerations
//!
//! Registry dependencies do not track the mtime of files. This is because
//! registry dependencies are not expected to change (if a new version is
//! used, the Package ID will change, causing a rebuild). Cargo currently
//! partially works with Docker caching. When a Docker image is built, it has
//! normal mtime information. However, when a step is cached, the nanosecond
//! portions of all files is zeroed out. Currently this works, but care must
//! be taken for situations like these.
//!
//! HFS on macOS only supports 1 second timestamps. This causes a significant
//! number of problems, particularly with Cargo's testsuite which does rapid
//! builds in succession. Other filesystems have various degrees of
//! resolution.
//!
//! Various weird filesystems (such as network filesystems) also can cause
//! complications. Network filesystems may track the time on the server
//! (except when the time is set manually such as with
//! `std::fs::set_times`). Not all filesystems support modifying the
//! mtime.
//!
//! See the [`A-rebuild-detection`] label on the issue tracker for more.
//!
//! [`check_filesystem`]: Fingerprint::check_filesystem
//! [`Metadata`]: crate::compiler::Metadata
//! [`Metadata::unit_id`]: crate::compiler::Metadata::unit_id
//! [`Metadata::c_metadata`]: crate::compiler::Metadata::c_metadata
//! [`Metadata::c_extra_filename`]: crate::compiler::Metadata::c_extra_filename
//! [`UnitHash`]: crate::compiler::UnitHash
//! [`Profile`]: crate::workspace::profiles::Profile
//! [`CompileMode`]: crate::compiler::CompileMode
//! [`Lto`]: crate::compiler::Lto
//! [`CompileKind`]: crate::compiler::CompileKind
//! [`JobQueue`]: super::job_queue::JobQueue
//! [`output_depinfo`]: super::output_depinfo()
//! [`CheckDepInfo`]: LocalFingerprint::CheckDepInfo
//! [`RerunIfChanged`]: LocalFingerprint::RerunIfChanged
//! [`CompileMode::RunCustomBuild`]: crate::compiler::CompileMode::RunCustomBuild
//! [`A-rebuild-detection`]: https://github.com/rust-lang/cargo/issues?q=is%3Aissue+is%3Aopen+label%3AA-rebuild-detection

mod dep_info;
mod dirty_reason;
mod rustdoc;

use std::collections::hash_map::Entry;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::hash::{self, Hash, Hasher};
use std::io::{self};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Context as _;
use anyhow::format_err;
use cargo_util::collections::{HashMap, HashSet};
use cargo_util::paths;
use cargo_util_schemas::manifest::TomlTrimPaths;
use filetime::FileTime;
use serde::de;
use serde::ser;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use super::BuildContext;
use super::BuildRunner;
use super::CompileMode;
use super::FileFlavor;
use super::Job;
use super::Unit;
use super::UnitIndex;
use super::Work;
use super::custom_build::BuildDeps;
use crate::compiler::unit_graph::UnitDep;
use crate::context::FingerprintMethod;
use crate::util;
use crate::util::errors::CargoResult;
use crate::util::interning::InternedString;
use crate::util::log_message::LogMessage;
use crate::util::{StableHasher, internal, path_args};
use crate::workspace::Package;
use crate::{CARGO_ENV, GlobalContext};

pub use self::dep_info::Checksum;
pub use self::dep_info::parse_dep_info;
pub use self::dep_info::parse_rustc_dep_info;
pub use self::dep_info::translate_dep_info;
pub use self::dirty_reason::DirtyReason;
pub use self::rustdoc::RustdocFingerprint;

/// Result of comparing fingerprints between the current and previous builds.
enum FingerprintComparison {
    /// The unit does not need rebuilding.
    Fresh,
    /// The unit needs rebuilding.
    Dirty {
        /// The reason why the unit is dirty.
        reason: DirtyReason,
    },
}

/// Determines whether a dirty unit is an early-cutoff candidate: its only
/// dirtiness is that a dependency is stale (about to be rebuilt), its own
/// local inputs are still fresh, and every dependency's recorded `.rmeta`
/// API hash matches the hash recorded in this unit's previous fingerprint.
///
/// When this returns `Some`, the unit is enqueued as fresh with a runtime
/// gate (see `Job::set_early_cutoff`): after dependencies finish, if every
/// dep's newly computed API hash still matches the recorded one, the unit
/// replays its cached output instead of recompiling; otherwise it compiles
/// normally. Planning-time freshness alone would be unsound, because a
/// public API edit in a dep is only observable once the dep has rebuilt.
///
/// Returns `(dep fingerprint, recorded API hash)` per dependency.
fn early_cutoff_candidate(
    build_runner: &mut BuildRunner<'_, '_>,
    _unit: &Unit,
    fingerprint: &Fingerprint,
    loc: &Path,
    parse_cache: &mut FingerprintParseCache,
) -> Option<Vec<(Arc<Fingerprint>, u64)>> {
    if build_runner.early_cutoff_candidates.is_none() {
        let set = compute_early_cutoff_candidates(build_runner, parse_cache);
        build_runner.early_cutoff_candidates = Some(set);
    }
    if !build_runner
        .early_cutoff_candidates
        .as_ref()
        .unwrap()
        .contains(&fingerprint.index)
    {
        return None;
    }

    let old = parse_cache.get_or_load_fingerprint(loc).parsed.clone()?;
    if old.deps.len() != fingerprint.deps.len() {
        return None;
    }
    let mut deps = Vec::with_capacity(fingerprint.deps.len());
    for (new_dep, old_dep) in fingerprint.deps.iter().zip(old.deps.iter()) {
        let recorded = old_dep.api_hash_value();
        let placeholder = new_dep.fingerprint.api_hash()?;
        // The fixpoint set already validated this pair: the recorded
        // value is either the placeholder itself, the dep's full hash
        // (transition from before API hashes existed), or the dep is
        // itself a candidate (whose placeholder is the gate reference).
        let gate_recorded = if placeholder == recorded {
            recorded
        } else {
            placeholder
        };
        deps.push((Arc::clone(&new_dep.fingerprint), gate_recorded));
    }
    Some(deps)
}

/// Per-unit data for the early-cutoff fixpoint computation.
struct CutoffLocal {
    /// (dep unit index, placeholder API hash, recorded API hash, dep full hash)
    deps: Vec<(UnitIndex, Option<u64>, u64, u64)>,
    /// Unit indices that depend on this unit (built once from the reverse
    /// edge map in `compute_early_cutoff_candidates`, O(E) total).
    dependents: Vec<UnitIndex>,
    /// Number of dep edges whose `recorded` matched neither placeholder
    /// nor full hash. The unit stays a candidate only while every such
    /// dep is itself still a candidate.
    dep_bad: usize,
    /// Number of dependents that start out neither candidates nor fresh.
    /// Removing a candidate increments this counter for each of its deps.
    dependent_bad: usize,
}

/// Parse-once cache of one unit's previous on-disk fingerprint files.
/// Held by the caller (the fixpoint / `prepare_target`) so each file is
/// read/deserialized exactly once per build even though several planning
/// queries consult it.
#[derive(Clone)]
pub(crate) struct CachedFingerprint {
    /// Raw short-hash file contents (`<loc>`); `None` when unreadable.
    short_hash: Option<String>,
    /// Parsed detailed fingerprint (`<loc>.json`); `None` when missing or
    /// unreadable/invalid — exactly when the old code's `.ok()?` guards
    /// failed.
    parsed: Option<Arc<Fingerprint>>,
}

/// Outcome of reading a unit's old fingerprint files, shared between the
/// planning queries that used to each re-read and re-parse independently:
/// `calculate()` (api_hash carry-over), `compare_old_fingerprint()`
/// (short hash + diagnostic JSON), `cutoff_local_eligible()` and
/// `early_cutoff_candidate()` (dep api_hash records).
pub(crate) fn load_cached_fingerprint(loc: &Path) -> CachedFingerprint {
    let json_path = loc.with_extension("json");
    let parsed = paths::read(&json_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Fingerprint>(&s).ok())
        .map(Arc::new);
    let short_hash = paths::read(loc).ok();
    CachedFingerprint { short_hash, parsed }
}

/// Per-build parse-once caches, threaded explicitly through the planning
/// queries below (instead of a new `BuildRunner` field, which lives in a
/// file owned by another lane). `calculate()` fills the fingerprint entry
/// for its unit; every other consumer reads the same entry instead of
/// re-reading the file. Keyed by path, so no `UnitIndex` lookup is needed.
#[derive(Default)]
pub(crate) struct FingerprintParseCache {
    pub fingerprints: HashMap<PathBuf, CachedFingerprint>,
    pub dep_infos: HashMap<PathBuf, Option<Arc<dep_info::RustcDepInfo>>>,
}

impl FingerprintParseCache {
    fn get_or_load_fingerprint(&mut self, loc: &Path) -> &CachedFingerprint {
        self.fingerprints
            .entry(loc.to_path_buf())
            .or_insert_with(|| load_cached_fingerprint(loc))
    }

    fn preloaded_fingerprint(
        &mut self,
        loc: &Path,
        cached: CachedFingerprint,
    ) -> &CachedFingerprint {
        self.fingerprints.entry(loc.to_path_buf()).or_insert(cached)
    }

    /// Parsed translated dep-info for `dep_info_path`, read at most once
    /// per cache lifetime. `dep_info::parse_dep_info` maps missing or
    /// corrupt files to `Ok(None)` and only propagates `?` from path
    /// canonicalization-free reads — cache that outcome verbatim; an
    /// `Err` is re-created from the message (unreachable today, since
    /// `parse_dep_info`'s only `?` is inside `EncodedDepInfo` handling
    /// which degrades to `Ok(None)`).
    fn dep_info(
        &mut self,
        pkg_root: &Path,
        build_root: &Path,
        ws_root: &Path,
        dep_info_path: &Path,
    ) -> CargoResult<Option<Arc<dep_info::RustcDepInfo>>> {
        let key = dep_info_path.to_path_buf();
        match self.dep_infos.entry(key) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(v) => {
                let parsed = parse_dep_info(pkg_root, build_root, ws_root, dep_info_path)?;
                Ok(v.insert(parsed.map(Arc::new)).clone())
            }
        }
    }
}

/// Computes the greatest fixpoint set of early-cutoff candidate units.
///
/// A unit is locally eligible when its only dirtiness is a stale dep, its
/// local inputs are fresh, and every dep has a placeholder `.rmeta` API
/// hash. The fixpoint then iteratively removes units where a dep's
/// recorded API hash matches neither its placeholder nor its full hash
/// (unless the dep is itself a candidate), or where a dependent will
/// compile in this build (neither fresh nor a candidate): replaying such
/// a unit would leave the dependent compiling against metadata that
/// embeds the dep's previous crate hash (E0460).
fn compute_early_cutoff_candidates(
    build_runner: &mut BuildRunner<'_, '_>,
    parse_cache: &mut FingerprintParseCache,
) -> HashSet<UnitIndex> {
    // Reverse-edge map, built ONCE in O(E): dep unit index -> dependent
    // unit indices. The old cutoff_local_eligible re-scanned the whole
    // unit graph per eligible unit to find this same list.
    let mut dependents_of: HashMap<UnitIndex, Vec<UnitIndex>> = HashMap::default();
    for (unit, deps) in &build_runner.bcx.unit_graph {
        let unit_index = build_runner.bcx.unit_to_index[unit];
        for dep in deps {
            let dep_index = build_runner.bcx.unit_to_index[&dep.unit];
            dependents_of.entry(dep_index).or_default().push(unit_index);
        }
    }

    let units: Vec<Unit> = build_runner.bcx.unit_graph.keys().cloned().collect();

    let mut locals: HashMap<UnitIndex, CutoffLocal> = HashMap::default();
    let mut fresh_normal: HashSet<UnitIndex> = HashSet::default();

    for unit in &units {
        // Doctest units have no fingerprint (`calculate` panics on them);
        // they also cannot be dependents whose compilation status matters
        // here beyond being conservatively treated as compiling.
        if unit.mode.is_doc_test() {
            continue;
        }
        // `calculate()` is memoized, so units already calculated by a
        // caller pay nothing here; units calculated here are reused later
        // by `prepare_target`. The freshness classification below is
        // read-only (no touch-on-use), and the cutoff eligibility check
        // itself early-outs on mode/fs_status before touching any file,
        // so units that cannot be candidates cost only the memoized
        // fingerprint lookup.
        let Ok(fp) = calculate(build_runner, unit, parse_cache) else {
            continue;
        };
        let loc = build_runner.files().fingerprint_file_path(unit, "");
        // Freshness classification WITHOUT the touch-on-use side effect:
        // the fixpoint only reads the result. `prepare_target` owns the
        // single touch for the unit it prepares.
        if matches!(
            compare_old_fingerprint_readonly(&loc, &fp, parse_cache),
            FingerprintComparison::Fresh
        ) {
            fresh_normal.insert(fp.index);
        } else if let Some(local) =
            cutoff_local_eligible(build_runner, unit, &fp, &loc, &dependents_of, parse_cache)
        {
            locals.insert(fp.index, local);
        }
    }

    // Worklist greatest-fixpoint. This computes the same set as the old
    // rescan loop: repeatedly remove any unit with a failing dep or a
    // compiling dependent. Each removal only affects its dependents (via
    // the dep condition) and its deps (via the dependent condition), so
    // propagation is edge-local and the total work is O(E). The result is
    // the greatest fixpoint because removals are monotone: a unit removed
    // at any round fails a condition under every later (smaller) candidate
    // set.
    let mut candidates: HashSet<UnitIndex> = locals.keys().cloned().collect();

    // Per-unit violation counters, initialized from the (static) local
    // eligibility data and the fresh set.
    for local in locals.values_mut() {
        local.dep_bad = local
            .deps
            .iter()
            .filter(|(dep_index, placeholder, recorded, full)| {
                *placeholder != Some(*recorded)
                    && *recorded != *full
                    && !candidates.contains(dep_index)
            })
            .count();
        local.dependent_bad = local
            .dependents
            .iter()
            .filter(|d| !candidates.contains(d) && !fresh_normal.contains(d))
            .count();
    }

    let mut worklist: Vec<UnitIndex> = Vec::new();
    let mut in_worklist: HashSet<UnitIndex> = HashSet::default();
    let push_worklist =
        |idx: UnitIndex, worklist: &mut Vec<UnitIndex>, in_worklist: &mut HashSet<UnitIndex>| {
            if candidates.contains(&idx) && in_worklist.insert(idx) {
                worklist.push(idx);
            }
        };
    for (idx, local) in &locals {
        if local.dep_bad > 0 || local.dependent_bad > 0 {
            push_worklist(*idx, &mut worklist, &mut in_worklist);
        }
    }

    while let Some(idx) = worklist.pop() {
        in_worklist.remove(&idx);
        if !candidates.remove(&idx) {
            continue;
        }
        let (dependents, deps_of_idx) = {
            let local = &locals[&idx];
            (local.dependents.clone(), local.deps.clone())
        };
        // Dependents of `idx` relied on `idx` being a candidate (dep
        // condition): losing the candidate breaks their dep edge, so
        // count it as a violation (the old loop re-evaluated the whole
        // condition each round; a unit stays out once any edge fails).
        for dependent in &dependents {
            let Some(dep_local) = locals.get_mut(dependent) else {
                continue;
            };
            if !candidates.contains(dependent) {
                continue;
            }
            for (dep_index, placeholder, recorded, full) in &dep_local.deps {
                if dep_index == &idx && *placeholder != Some(*recorded) && *recorded != *full {
                    dep_local.dep_bad += 1;
                }
            }
            if dep_local.dep_bad + dep_local.dependent_bad > 0 && in_worklist.insert(*dependent) {
                worklist.push(*dependent);
            }
        }
        // Deps of `idx` relied on `idx` being a candidate-or-fresh
        // dependent; removing `idx` from the candidates leaves a
        // compiling dependent for each of them.
        for (dep_index, _, _, _) in &deps_of_idx {
            let Some(dep_local) = locals.get_mut(dep_index) else {
                continue;
            };
            if !candidates.contains(dep_index) {
                continue;
            }
            // `idx` appears in dep_local.dependents exactly once (the
            // reverse-edge map preserves graph edges), so one increment
            // per dep edge of `idx` on `dep_index` is correct.
            dep_local.dependent_bad += 1;
            if dep_local.dep_bad + dep_local.dependent_bad > 0 && in_worklist.insert(*dep_index) {
                worklist.push(*dep_index);
            }
        }
    }
    candidates
}

/// Checks the per-unit (non-graph) early-cutoff eligibility conditions.
fn cutoff_local_eligible(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    fingerprint: &Fingerprint,
    loc: &Path,
    dependents_of: &HashMap<UnitIndex, Vec<UnitIndex>>,
    parse_cache: &mut FingerprintParseCache,
) -> Option<CutoffLocal> {
    if !matches!(
        unit.mode,
        CompileMode::Build | CompileMode::Check { test: false }
    ) {
        return None;
    }

    // Linking units (binaries, tests, benches, examples, dylibs/cdylibs,
    // proc-macros) must never skip compilation via early cutoff in
    // Build/Test modes: their outputs embed dep crate hashes, so replaying
    // them after a dep rebuilt with a private-only edit would either
    // stale-link the final artifact or fail downstream with E0460. Only
    // non-linking units (intermediate rlibs, `cargo check` units) may be
    // cut off; the fixpoint's dependent condition then also forces their
    // lib dependencies to compile whenever a linking dependent will.
    if (matches!(unit.mode, CompileMode::Build) || unit.mode.is_rustc_test())
        && unit.requires_upstream_objects()
    {
        return None;
    }

    // Only dependency-driven dirtiness is cutoff-eligible.
    // `check_filesystem` checks outputs and deps before local inputs, so
    // local freshness is verified separately below.
    match &fingerprint.fs_status {
        FsStatus::StaleDepFingerprint { .. } | FsStatus::StaleDependency { .. } => {}
        _ => return None,
    }

    let old = parse_cache.get_or_load_fingerprint(loc).parsed.clone()?;
    if old.deps.len() != fingerprint.deps.len() {
        return None;
    }

    // Local inputs must be fresh.
    let build_root = build_root(build_runner);
    let ws_root = build_runner.bcx.ws.root().to_path_buf();
    let cargo_exe = build_runner.bcx.gctx.cargo_exe().ok()?;
    {
        let local = fingerprint.local.lock().unwrap();
        for local in local.iter() {
            let stale = local
                .find_stale_item(
                    &mut build_runner.mtime_cache,
                    &mut build_runner.checksum_cache,
                    &unit.pkg,
                    &build_root,
                    &ws_root,
                    &cargo_exe,
                    build_runner.bcx.gctx,
                    parse_cache,
                )
                .ok()?;
            if stale.is_some() {
                return None;
            }
        }
    }

    let mut deps = Vec::with_capacity(fingerprint.deps.len());
    for (new_dep, old_dep) in fingerprint.deps.iter().zip(old.deps.iter()) {
        if new_dep.pkg_id != old_dep.pkg_id || new_dep.name != old_dep.name {
            return None;
        }
        // Units without `.rmeta` (proc-macros, build scripts) have no
        // placeholder API hash and always force dependents to rebuild.
        deps.push((
            new_dep.fingerprint.index,
            new_dep.fingerprint.api_hash(),
            old_dep.api_hash_value(),
            new_dep.fingerprint.hash_u64(),
        ));
    }

    let dependents = dependents_of
        .get(&fingerprint.index)
        .cloned()
        .unwrap_or_default();

    Some(CutoffLocal {
        deps,
        dependents,
        dep_bad: 0,
        dependent_bad: 0,
    })
}

/// Determines if a [`Unit`] is up-to-date, and if not prepares necessary work to
/// update the persisted fingerprint.
///
/// This function will inspect `Unit`, calculate a fingerprint for it, and then
/// return an appropriate [`Job`] to run. The returned `Job` will be a noop if
/// `unit` is considered "fresh", or if it was previously built and cached.
/// Otherwise the `Job` returned will write out the true fingerprint to the
/// filesystem, to be executed after the unit's work has completed.
///
/// The `force` flag is a way to force the `Job` to be "dirty", or always
/// update the fingerprint. **Beware using this flag** because it does not
/// transitively propagate throughout the dependency graph, it only forces this
/// one unit which is very unlikely to be what you want unless you're
/// exclusively talking about top-level units.
#[tracing::instrument(
    skip(build_runner, unit),
    fields(package_id = %unit.pkg.package_id(), target = unit.target.name())
)]
pub fn prepare_target(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    force: bool,
) -> CargoResult<Job> {
    let bcx = build_runner.bcx;
    let loc = build_runner.files().fingerprint_file_path(unit, "");

    debug!("fingerprint at: {}", loc.display());

    // Figure out if this unit is up to date. After calculating the fingerprint
    // compare it to an old version, if any, and attempt to print diagnostic
    // information about failed comparisons to aid in debugging.
    let mut parse_cache = FingerprintParseCache::default();
    let fingerprint = calculate(build_runner, unit, &mut parse_cache)?;
    let dirty_reason =
        match compare_old_fingerprint(unit, &loc, &*fingerprint, force, true, &mut parse_cache) {
            FingerprintComparison::Fresh => None,
            FingerprintComparison::Dirty { reason } => Some(reason),
        };

    // Early cutoff: if the only dirtiness is a stale dependency whose
    // recorded API hash still matches, this unit may not need to rebuild
    // at all. The decision is deferred to a runtime gate in the job (see
    // `early_cutoff_candidate`); for logging and scheduling purposes the
    // unit is treated as fresh.
    let cutoff_deps = if dirty_reason.is_some() && !force {
        early_cutoff_candidate(build_runner, unit, &fingerprint, &loc, &mut parse_cache)
    } else {
        None
    };

    if let Some(logger) = bcx.logger {
        let index = bcx.unit_to_index[unit];
        let mut cause = None;
        let status = match dirty_reason.as_ref() {
            Some(reason) if cutoff_deps.is_none() && reason.is_fresh_build() => {
                util::log_message::FingerprintStatus::New
            }
            Some(reason) if cutoff_deps.is_none() => {
                cause = Some(reason.clone());
                util::log_message::FingerprintStatus::Dirty
            }
            _ => util::log_message::FingerprintStatus::Fresh,
        };
        logger.log(LogMessage::UnitFingerprint {
            index,
            status,
            cause,
        });
    }

    let Some(dirty_reason) = dirty_reason else {
        return Ok(Job::new_fresh());
    };

    // We're going to rebuild, so ensure the source of the crate passes all
    // verification checks before we build it.
    //
    // The `Source::verify` method is intended to allow sources to execute
    // pre-build checks to ensure that the relevant source code is all
    // up-to-date and as expected. This is currently used primarily for
    // directory sources which will use this hook to perform an integrity check
    // on all files in the source to ensure they haven't changed. If they have
    // changed then an error is issued.
    let source_id = unit.pkg.package_id().source_id();
    let sources = bcx.packages.sources();
    let source = sources
        .get(source_id)
        .ok_or_else(|| internal("missing package source"))?;
    source.verify(unit.pkg.package_id())?;

    // Clear out the old fingerprint file if it exists. This protects when
    // compilation is interrupted leaving a corrupt file. For example, a
    // project with a lib.rs and integration test (two units):
    //
    // 1. Build the library and integration test.
    // 2. Make a change to lib.rs (NOT the integration test).
    // 3. Build the integration test, hit Ctrl-C while linking. With gcc, this
    //    will leave behind an incomplete executable (zero size, or partially
    //    written). NOTE: The library builds successfully, it is the linking
    //    of the integration test that we are interrupting.
    // 4. Build the integration test again.
    //
    // Without the following line, then step 3 will leave a valid fingerprint
    // on the disk. Then step 4 will think the integration test is "fresh"
    // because:
    //
    // - There is a valid fingerprint hash on disk (written in step 1).
    // - The mtime of the output file (the corrupt integration executable
    //   written in step 3) is newer than all of its dependencies.
    // - The mtime of the integration test fingerprint dep-info file (written
    //   in step 1) is newer than the integration test's source files, because
    //   we haven't modified any of its source files.
    //
    // But the executable is corrupt and needs to be rebuilt. Clearing the
    // fingerprint at step 3 ensures that Cargo never mistakes a partially
    // written output as up-to-date.
    if loc.exists() {
        // Truncate instead of delete so that compare_old_fingerprint will
        // still log the reason for the fingerprint failure instead of just
        // reporting "failed to read fingerprint" during the next build if
        // this build fails.
        paths::write(&loc, b"")?;
    }

    let write_fingerprint = if unit.mode.is_run_custom_build() {
        // For build scripts the `local` field of the fingerprint may change
        // while we're executing it. For example it could be in the legacy
        // "consider everything a dependency mode" and then we switch to "deps
        // are explicitly specified" mode.
        //
        // To handle this movement we need to regenerate the `local` field of a
        // build script's fingerprint after it's executed. We do this by
        // using the `build_script_local_fingerprints` function which returns a
        // thunk we can invoke on a foreign thread to calculate this.
        let build_script_outputs = Arc::clone(&build_runner.build_script_outputs);
        let metadata = build_runner.get_run_build_script_metadata(unit);
        let (gen_local, _overridden) = build_script_local_fingerprints(build_runner, unit)?;
        let output_path = build_runner.build_explicit_deps[unit]
            .build_script_output
            .clone();
        Work::new(move |_| {
            let outputs = build_script_outputs.lock().unwrap();
            let output = outputs
                .get(metadata)
                .expect("output must exist after running");
            let deps = BuildDeps::new(&output_path, Some(output));

            // FIXME: it's basically buggy that we pass `None` to `call_box`
            // here. See documentation on `build_script_local_fingerprints`
            // below for more information. Despite this just try to proceed and
            // hobble along if it happens to return `Some`.
            if let Some(new_local) = (gen_local)(&deps, None)? {
                *fingerprint.local.lock().unwrap() = new_local;
            }

            write_fingerprint(&loc, &fingerprint)
        })
    } else {
        Work::new(move |_| write_fingerprint(&loc, &fingerprint))
    };

    if let Some(cutoff_deps) = cutoff_deps {
        // Fresh for scheduling/logging purposes, with the fingerprint
        // write chained after the gate work (which the caller installs
        // via `Job::before`): if the gate replays, this rewrites the
        // same fingerprint; if it compiles, it records the new one.
        let mut job = Job::new_fresh();
        job.after(write_fingerprint);
        job.set_early_cutoff(cutoff_deps);
        return Ok(job);
    }

    Ok(Job::new_dirty(write_fingerprint, dirty_reason))
}

/// Dependency edge information for fingerprints. This is generated for each
/// dependency and is stored in a [`Fingerprint`].
#[derive(Clone)]
struct DepFingerprint {
    /// The hash of the package id that this dependency points to
    pkg_id: u64,
    /// The crate name we're using for this dependency, which if we change we'll
    /// need to recompile!
    name: InternedString,
    /// Whether or not this dependency is flagged as a public dependency or not.
    public: bool,
    /// The dependency's fingerprint we recursively point to, containing all the
    /// other hash information we'd otherwise need.
    fingerprint: Arc<Fingerprint>,
    /// Snapshot of the dep's effective API hash taken when this
    /// `DepFingerprint` was constructed (planning time), for deps that
    /// emit `.rmeta`. Serialized and hashed instead of reading the dep's
    /// live API hash at write time: a pipelined dependent may finish (and
    /// write its fingerprint) before the dep's worker has recorded its
    /// new `.rmeta` hash, and the snapshot is the deterministic value
    /// both sides compare. `None` for deps without `.rmeta` (build
    /// scripts, proc-macros), whose fingerprints can legitimately change
    /// at write time (e.g. regenerated `rerun-if` locals) and which
    /// therefore use the live effective hash as before.
    api_hash: Option<u64>,
}

/// A fingerprint can be considered to be a "short string" representing the
/// state of a world for a package.
///
/// If a fingerprint ever changes, then the package itself needs to be
/// recompiled. Inputs to the fingerprint include source code modifications,
/// compiler flags, compiler version, etc. This structure is not simply a
/// `String` due to the fact that some fingerprints cannot be calculated lazily.
///
/// Path sources, for example, use the mtime of the corresponding dep-info file
/// as a fingerprint (all source files must be modified *before* this mtime).
/// This dep-info file is not generated, however, until after the crate is
/// compiled. As a result, this structure can be thought of as a fingerprint
/// to-be. The actual value can be calculated via [`hash_u64()`], but the operation
/// may fail as some files may not have been generated.
///
/// Note that dependencies are taken into account for fingerprints because rustc
/// requires that whenever an upstream crate is recompiled that all downstream
/// dependents are also recompiled. This is typically tracked through
/// [`DependencyQueue`], but it also needs to be retained here because Cargo can
/// be interrupted while executing, losing the state of the [`DependencyQueue`]
/// graph.
///
/// [`hash_u64()`]: crate::compiler::fingerprint::Fingerprint::hash_u64
/// [`DependencyQueue`]: crate::util::DependencyQueue
#[derive(Serialize, Deserialize)]
pub struct Fingerprint {
    /// Hash of the version of `rustc` used.
    rustc: u64,
    /// Sorted list of cfg features enabled.
    features: String,
    /// Sorted list of all the declared cfg features.
    declared_features: String,
    /// Hash of the `Target` struct, including the target name,
    /// package-relative source path, edition, etc.
    target: u64,
    /// Hash of the [`Profile`], [`CompileMode`], and any extra flags passed via
    /// `cargo rustc` or `cargo rustdoc`.
    ///
    /// [`Profile`]: crate::workspace::profiles::Profile
    /// [`CompileMode`]: crate::compiler::CompileMode
    profile: u64,
    /// Hash of the path to the base source file. This is relative to the
    /// workspace root for path members, or absolute for other sources.
    path: u64,
    /// Fingerprints of dependencies.
    deps: Vec<DepFingerprint>,
    /// Information about the inputs that affect this Unit (such as source
    /// file mtimes or build script environment variables).
    local: Mutex<Vec<LocalFingerprint>>,
    /// RUSTFLAGS/RUSTDOCFLAGS environment variable value (or config value).
    rustflags: Vec<String>,
    /// Hash of various config settings that change how things are compiled.
    config: u64,
    /// The rustc target. This is only relevant for `.json` files, otherwise
    /// the metadata hash segregates the units.
    compile_kind: u64,
    /// Hash of the `.rmeta` file bytes produced by this unit, used for
    /// early cutoff of downstream units. `None` until computed, or when
    /// this unit does not emit `.rmeta` (proc-macros, binaries, build
    /// scripts), in which case downstream units fall back to the full
    /// fingerprint hash. Interior mutability mirrors `local`: the hash is
    /// computed by the worker thread after rustc produces the `.rmeta`,
    /// long after this fingerprint was calculated at planning time.
    #[serde(default)]
    api_hash: Mutex<Option<u64>>,

    /// Cached hash of the [`Fingerprint`] struct. Used to improve performance
    /// for hashing.
    #[serde(skip)]
    memoized_hash: Mutex<Option<u64>>,
    /// Unit index for this fingerprint, used for tracing cascading rebuilds.
    /// Not persisted to disk as indices can change between builds.
    #[serde(skip)]
    index: UnitIndex,
    /// Description of whether the filesystem status for this unit is up to date
    /// or should be considered stale.
    #[serde(skip)]
    fs_status: FsStatus,
    /// Files, relative to `target_root`, that are produced by the step that
    /// this `Fingerprint` represents. This is used to detect when the whole
    /// fingerprint is out of date if this is missing, or if previous
    /// fingerprints output files are regenerated and look newer than this one.
    #[serde(skip)]
    outputs: Vec<PathBuf>,
}

/// Indication of the status on the filesystem for a particular unit.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(tag = "fs_status", rename_all = "kebab-case")]
pub enum FsStatus {
    /// This unit is to be considered stale, even if hash information all
    /// matches.
    #[default]
    Stale,

    /// File system inputs have changed (or are missing), or there were
    /// changes to the environment variables that affect this unit. See
    /// the variants of [`StaleItem`] for more information.
    StaleItem(StaleItem),

    /// A dependency was stale.
    StaleDependency {
        unit: UnitIndex,
        #[serde(with = "serde_file_time")]
        dep_mtime: FileTime,
        #[serde(with = "serde_file_time")]
        max_mtime: FileTime,
    },

    /// A dependency's fingerprint was stale.
    StaleDepFingerprint { unit: UnitIndex },

    /// This unit is up-to-date. `mtime` is the mtime of the unit's
    /// `.timestamp` file for dependents to compare against. It is `None` if
    /// the unit has no outputs.
    #[serde(skip)]
    UpToDate { mtime: Option<FileTime> },
}

impl FsStatus {
    fn up_to_date(&self) -> bool {
        match self {
            FsStatus::UpToDate { .. } => true,
            FsStatus::Stale
            | FsStatus::StaleItem(_)
            | FsStatus::StaleDependency { .. }
            | FsStatus::StaleDepFingerprint { .. } => false,
        }
    }
}

mod serde_file_time {
    use filetime::FileTime;
    use serde::Deserialize;
    use serde::Serialize;

    /// Serialize FileTime as milliseconds with nano.
    pub(super) fn serialize<S>(ft: &FileTime, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let secs_as_millis = ft.unix_seconds() as f64 * 1000.0;
        let nanos_as_millis = ft.nanoseconds() as f64 / 1_000_000.0;
        (secs_as_millis + nanos_as_millis).serialize(s)
    }

    /// Deserialize FileTime from milliseconds with nano.
    pub(super) fn deserialize<'de, D>(d: D) -> Result<FileTime, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let millis = f64::deserialize(d)?;
        let secs = (millis / 1000.0) as i64;
        let nanos = ((millis % 1000.0) * 1_000_000.0) as u32;
        Ok(FileTime::from_unix_time(secs, nanos))
    }
}

impl Serialize for DepFingerprint {
    fn serialize<S>(&self, ser: S) -> Result<S::Ok, S::Error>
    where
        S: ser::Serializer,
    {
        (
            &self.pkg_id,
            &self.name,
            &self.public,
            &self.api_hash_value(),
        )
            .serialize(ser)
    }
}

impl<'de> Deserialize<'de> for DepFingerprint {
    fn deserialize<D>(d: D) -> Result<DepFingerprint, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let (pkg_id, name, public, hash) = <(u64, String, bool, u64)>::deserialize(d)?;
        Ok(DepFingerprint {
            pkg_id,
            name: name.into(),
            public,
            api_hash: Some(hash),
            fingerprint: Arc::new(Fingerprint {
                memoized_hash: Mutex::new(Some(hash)),
                api_hash: Mutex::new(Some(hash)),
                ..Fingerprint::new()
            }),
        })
    }
}

/// A `LocalFingerprint` represents something that we use to detect direct
/// changes to a `Fingerprint`.
///
/// This is where we track file information, env vars, etc. This
/// `LocalFingerprint` struct is hashed and if the hash changes will force a
/// recompile of any fingerprint it's included into. Note that the "local"
/// terminology comes from the fact that it only has to do with one crate, and
/// `Fingerprint` tracks the transitive propagation of fingerprint changes.
///
/// Note that because this is hashed its contents are carefully managed. Like
/// mentioned in the above module docs, we don't want to hash absolute paths or
/// mtime information.
///
/// Also note that a `LocalFingerprint` is used in `check_filesystem` to detect
/// when the filesystem contains stale information (based on mtime currently).
/// The paths here don't change much between compilations but they're used as
/// inputs when we probe the filesystem looking at information.
#[derive(Debug, Serialize, Deserialize, Hash)]
enum LocalFingerprint {
    /// This is a precalculated fingerprint which has an opaque string we just
    /// hash as usual. This variant is primarily used for rustdoc where we
    /// don't have a dep-info file to compare against.
    ///
    /// This is also used for build scripts with no `rerun-if-*` statements, but
    /// that's overall a mistake and causes bugs in Cargo. We shouldn't use this
    /// for build scripts.
    Precalculated(String),

    /// This is used for crate compilations. The `dep_info` file is a relative
    /// path anchored at `target_root(...)` to the dep-info file that Cargo
    /// generates (which is a custom serialization after parsing rustc's own
    /// `dep-info` output).
    ///
    /// The `dep_info` file, when present, also lists a number of other files
    /// for us to look at. If any of those files are newer than this file then
    /// we need to recompile.
    ///
    /// If the `fingerprint` is [`FingerprintMethod::Content`] then the `dep_info` file is expected to
    /// contain file checksums instead of file mtimes.
    CheckDepInfo {
        dep_info: PathBuf,
        fingerprint: FingerprintMethod,
    },

    /// This represents a nonempty set of `rerun-if-changed` annotations printed
    /// out by a build script. The `output` file is a relative file anchored at
    /// `target_root(...)` which is the actual output of the build script. That
    /// output has already been parsed and the paths printed out via
    /// `rerun-if-changed` are listed in `paths`. The `paths` field is relative
    /// to `pkg.root()`
    ///
    /// This is considered up-to-date if all of the `paths` are older than
    /// `output`, otherwise we need to recompile.
    RerunIfChanged {
        output: PathBuf,
        paths: Vec<PathBuf>,
    },

    /// This represents a single `rerun-if-env-changed` annotation printed by a
    /// build script. The exact env var and value are hashed here. There's no
    /// filesystem dependence here, and if the values are changed the hash will
    /// change forcing a recompile.
    RerunIfEnvChanged { var: String, val: Option<String> },
}

/// See [`FsStatus::StaleItem`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "stale_item", rename_all = "kebab-case")]
pub enum StaleItem {
    MissingFile {
        path: PathBuf,
    },
    UnableToReadFile {
        path: PathBuf,
    },
    FailedToReadMetadata {
        path: PathBuf,
    },
    FileSizeChanged {
        path: PathBuf,
        old_size: u64,
        new_size: u64,
    },
    ChangedFile {
        reference: PathBuf,
        #[serde(with = "serde_file_time")]
        reference_mtime: FileTime,
        stale: PathBuf,
        #[serde(with = "serde_file_time")]
        stale_mtime: FileTime,
    },
    ChangedChecksum {
        source: PathBuf,
        stored_checksum: Checksum,
        new_checksum: Checksum,
    },
    MissingChecksum {
        path: PathBuf,
    },
    ChangedEnv {
        var: String,
        previous: Option<String>,
        current: Option<String>,
    },
}

impl LocalFingerprint {
    /// Read the environment variable of the given env `key`, and creates a new
    /// [`LocalFingerprint::RerunIfEnvChanged`] for it. The `env_config` is used firstly
    /// to check if the env var is set in the config system as some envs need to be overridden.
    /// If not, it will fallback to `std::env::var`.
    ///
    // TODO: `std::env::var` is allowed at this moment. Should figure out
    // if it makes sense if permitting to read env from the env snapshot.
    #[allow(clippy::disallowed_methods)]
    fn from_env<K: AsRef<str>>(
        key: K,
        env_config: &Arc<HashMap<String, OsString>>,
    ) -> LocalFingerprint {
        let key = key.as_ref();
        let var = key.to_owned();
        let val = if let Some(val) = env_config.get(key) {
            val.to_str().map(ToOwned::to_owned)
        } else {
            env::var(key).ok()
        };
        LocalFingerprint::RerunIfEnvChanged { var, val }
    }

    /// Checks dynamically at runtime if this `LocalFingerprint` has a stale
    /// item inside of it.
    ///
    /// The main purpose of this function is to handle two different ways
    /// fingerprints can be invalidated:
    ///
    /// * One is a dependency listed in rustc's dep-info files is invalid. Note
    ///   that these could either be env vars or files. We check both here.
    ///
    /// * Another is the `rerun-if-changed` directive from build scripts. This
    ///   is where we'll find whether files have actually changed
    fn find_stale_item(
        &self,
        mtime_cache: &mut HashMap<PathBuf, FileTime>,
        checksum_cache: &mut HashMap<PathBuf, Checksum>,
        pkg: &Package,
        build_root: &Path,
        ws_root: &Path,
        cargo_exe: &Path,
        gctx: &GlobalContext,
        parse_cache: &mut FingerprintParseCache,
    ) -> CargoResult<Option<StaleItem>> {
        let pkg_root = pkg.root();
        match self {
            // We need to parse `dep_info`, learn about the crate's dependencies.
            //
            // For each env var we see if our current process's env var still
            // matches, and for each file we see if any of them are newer than
            // the `dep_info` file itself whose mtime represents the start of
            // rustc.
            LocalFingerprint::CheckDepInfo {
                dep_info,
                fingerprint,
            } => {
                let dep_info = build_root.join(dep_info);
                let Some(info) = parse_cache.dep_info(pkg_root, build_root, ws_root, &dep_info)?
                else {
                    return Ok(Some(StaleItem::MissingFile { path: dep_info }));
                };
                for (key, previous) in info.env.iter() {
                    if let Some(value) = pkg.manifest().metadata().env_var(key.as_str()) {
                        if Some(value.as_ref()) == previous.as_deref() {
                            continue;
                        }
                    }

                    let current = if key == CARGO_ENV {
                        Some(cargo_exe.to_str().ok_or_else(|| {
                            format_err!(
                                "cargo exe path {} must be valid UTF-8",
                                cargo_exe.display()
                            )
                        })?)
                    } else {
                        if let Some(value) = gctx.env_config()?.get(key) {
                            value.to_str()
                        } else {
                            gctx.get_env(key).ok()
                        }
                    };
                    if current == previous.as_deref() {
                        continue;
                    }
                    return Ok(Some(StaleItem::ChangedEnv {
                        var: key.clone(),
                        previous: previous.clone(),
                        current: current.map(Into::into),
                    }));
                }
                match fingerprint {
                    FingerprintMethod::Content => Ok(find_stale_file(
                        mtime_cache,
                        checksum_cache,
                        &dep_info,
                        info.files.iter().map(|(file, checksum)| (file, *checksum)),
                        *fingerprint,
                    )),
                    FingerprintMethod::Mtime => Ok(find_stale_file(
                        mtime_cache,
                        checksum_cache,
                        &dep_info,
                        info.files.keys().map(|p| (p, None)),
                        *fingerprint,
                    )),
                }
            }

            // We need to verify that no paths listed in `paths` are newer than
            // the `output` path itself, or the last time the build script ran.
            LocalFingerprint::RerunIfChanged { output, paths } => Ok(find_stale_file(
                mtime_cache,
                checksum_cache,
                &build_root.join(output),
                paths.iter().map(|p| (pkg_root.join(p), None)),
                FingerprintMethod::Mtime,
            )),

            // These have no dependencies on the filesystem, and their values
            // are included natively in the `Fingerprint` hash so nothing
            // tocheck for here.
            LocalFingerprint::RerunIfEnvChanged { .. } => Ok(None),
            LocalFingerprint::Precalculated(..) => Ok(None),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            LocalFingerprint::Precalculated(..) => "precalculated",
            LocalFingerprint::CheckDepInfo { .. } => "dep-info",
            LocalFingerprint::RerunIfChanged { .. } => "rerun-if-changed",
            LocalFingerprint::RerunIfEnvChanged { .. } => "rerun-if-env-changed",
        }
    }
}

impl Fingerprint {
    fn new() -> Fingerprint {
        Fingerprint {
            rustc: 0,
            features: String::new(),
            declared_features: String::new(),
            target: 0,
            profile: 0,
            path: 0,
            deps: Vec::new(),
            local: Mutex::new(Vec::new()),
            rustflags: Vec::new(),
            config: 0,
            compile_kind: 0,
            api_hash: Mutex::new(None),
            memoized_hash: Mutex::new(None),
            index: UnitIndex::default(),
            fs_status: FsStatus::Stale,
            outputs: Vec::new(),
        }
    }

    /// For performance reasons fingerprints will memoize their own hash, but
    /// there's also internal mutability with its `local` field which can
    /// change, for example with build scripts, during a build.
    ///
    /// This method can be used to bust all memoized hashes just before a build
    /// to ensure that after a build completes everything is up-to-date.
    pub fn clear_memoized(&self) {
        *self.memoized_hash.lock().unwrap() = None;
    }

    fn hash_u64(&self) -> u64 {
        if let Some(s) = *self.memoized_hash.lock().unwrap() {
            return s;
        }
        let ret = util::hash_u64(self);
        *self.memoized_hash.lock().unwrap() = Some(ret);
        ret
    }

    /// The `.rmeta` API hash of this unit, if one has been recorded.
    pub(crate) fn api_hash(&self) -> Option<u64> {
        *self.api_hash.lock().unwrap()
    }

    /// Records the `.rmeta` API hash computed by the worker thread (or
    /// carried over from the previous fingerprint file at calculation
    /// time).
    pub(crate) fn set_api_hash(&self, hash: u64) {
        *self.api_hash.lock().unwrap() = Some(hash);
    }

    /// The effective hash downstream units should use for this dependency:
    /// the `.rmeta` API hash when available, falling back to the full
    /// fingerprint hash for units that do not emit `.rmeta`.
    pub(crate) fn api_hash_value(&self) -> u64 {
        self.api_hash().unwrap_or_else(|| self.hash_u64())
    }

    /// Compares this fingerprint with an old version which was previously
    /// serialized to filesystem.
    ///
    /// The purpose of this is exclusively to produce a diagnostic message
    /// [`DirtyReason`], indicating why we're recompiling something.
    fn compare(&self, old: &Fingerprint) -> DirtyReason {
        if self.rustc != old.rustc {
            return DirtyReason::RustcChanged;
        }
        if self.features != old.features {
            return DirtyReason::FeaturesChanged {
                old: old.features.clone(),
                new: self.features.clone(),
            };
        }
        if self.declared_features != old.declared_features {
            return DirtyReason::DeclaredFeaturesChanged {
                old: old.declared_features.clone(),
                new: self.declared_features.clone(),
            };
        }
        if self.target != old.target {
            return DirtyReason::TargetConfigurationChanged;
        }
        if self.path != old.path {
            return DirtyReason::PathToSourceChanged;
        }
        if self.profile != old.profile {
            return DirtyReason::ProfileConfigurationChanged;
        }
        if self.rustflags != old.rustflags {
            return DirtyReason::RustflagsChanged {
                old: old.rustflags.clone(),
                new: self.rustflags.clone(),
            };
        }
        if self.config != old.config {
            return DirtyReason::ConfigSettingsChanged;
        }
        if self.compile_kind != old.compile_kind {
            return DirtyReason::CompileKindChanged;
        }
        let my_local = self.local.lock().unwrap();
        let old_local = old.local.lock().unwrap();
        if my_local.len() != old_local.len() {
            return DirtyReason::LocalLengthsChanged;
        }
        for (new, old) in my_local.iter().zip(old_local.iter()) {
            match (new, old) {
                (LocalFingerprint::Precalculated(a), LocalFingerprint::Precalculated(b)) => {
                    if a != b {
                        return DirtyReason::PrecalculatedComponentsChanged {
                            old: b.to_string(),
                            new: a.to_string(),
                        };
                    }
                }
                (
                    LocalFingerprint::CheckDepInfo {
                        dep_info: a_dep,
                        fingerprint: fingerprint_a,
                    },
                    LocalFingerprint::CheckDepInfo {
                        dep_info: b_dep,
                        fingerprint: fingerprint_b,
                    },
                ) => {
                    if a_dep != b_dep {
                        return DirtyReason::DepInfoOutputChanged {
                            old: b_dep.clone(),
                            new: a_dep.clone(),
                        };
                    }
                    if fingerprint_a != fingerprint_b {
                        return DirtyReason::FingerprintMethodChanged {
                            old: *fingerprint_b,
                            new: *fingerprint_a,
                        };
                    }
                }
                (
                    LocalFingerprint::RerunIfChanged {
                        output: a_out,
                        paths: a_paths,
                    },
                    LocalFingerprint::RerunIfChanged {
                        output: b_out,
                        paths: b_paths,
                    },
                ) => {
                    if a_out != b_out {
                        return DirtyReason::RerunIfChangedOutputFileChanged {
                            old: b_out.clone(),
                            new: a_out.clone(),
                        };
                    }
                    if a_paths != b_paths {
                        return DirtyReason::RerunIfChangedOutputPathsChanged {
                            old: b_paths.clone(),
                            new: a_paths.clone(),
                        };
                    }
                }
                (
                    LocalFingerprint::RerunIfEnvChanged {
                        var: a_key,
                        val: a_value,
                    },
                    LocalFingerprint::RerunIfEnvChanged {
                        var: b_key,
                        val: b_value,
                    },
                ) => {
                    if *a_key != *b_key {
                        return DirtyReason::EnvVarsChanged {
                            old: b_key.clone(),
                            new: a_key.clone(),
                        };
                    }
                    if *a_value != *b_value {
                        return DirtyReason::EnvVarChanged {
                            name: a_key.clone(),
                            old_value: b_value.clone(),
                            new_value: a_value.clone(),
                        };
                    }
                }
                (a, b) => {
                    return DirtyReason::LocalFingerprintTypeChanged {
                        old: b.kind().to_owned(),
                        new: a.kind().to_owned(),
                    };
                }
            }
        }

        if self.deps.len() != old.deps.len() {
            return DirtyReason::NumberOfDependenciesChanged {
                old: old.deps.len(),
                new: self.deps.len(),
            };
        }
        for (a, b) in self.deps.iter().zip(old.deps.iter()) {
            if a.name != b.name {
                return DirtyReason::UnitDependencyNameChanged {
                    old: b.name,
                    new: a.name,
                };
            }

            // Only report a dep API change here when the filesystem is
            // otherwise up to date; when a dep is stale, the fs-status
            // reason below ("dependency was rebuilt") is more accurate.
            if a.api_hash_value() != b.api_hash_value() && self.fs_status.up_to_date() {
                return DirtyReason::UnitDependencyInfoChanged {
                    unit: a.fingerprint.index,
                };
            }
        }

        if !self.fs_status.up_to_date() {
            return DirtyReason::FsStatusOutdated(self.fs_status.clone());
        }

        // This typically means some filesystem modifications happened or
        // something transitive was odd. In general we should strive to provide
        // a better error message than this, so if you see this message a lot it
        // likely means this method needs to be updated!
        DirtyReason::NothingObvious
    }

    /// Dynamically inspect the local filesystem to update the `fs_status` field
    /// of this `Fingerprint`.
    ///
    /// This function is used just after a `Fingerprint` is constructed to check
    /// the local state of the filesystem and propagate any dirtiness from
    /// dependencies up to this unit as well. This function assumes that the
    /// unit starts out as [`FsStatus::Stale`] and then it will optionally switch
    /// it to `UpToDate` if it can.
    fn check_filesystem(
        &mut self,
        mtime_cache: &mut HashMap<PathBuf, FileTime>,
        checksum_cache: &mut HashMap<PathBuf, Checksum>,
        pkg: &Package,
        build_root: &Path,
        ws_root: &Path,
        cargo_exe: &Path,
        gctx: &GlobalContext,
        timestamp_file: &Path,
        parse_cache: &mut FingerprintParseCache,
    ) -> CargoResult<()> {
        assert!(!self.fs_status.up_to_date());

        let pkg_root = pkg.root();

        for output in self.outputs.iter() {
            if std::fs::metadata(output).is_err() {
                // This output probably doesn't exist, so leave ourselves as
                // stale and bail out.
                let item = StaleItem::FailedToReadMetadata {
                    path: output.clone(),
                };
                self.fs_status = FsStatus::StaleItem(item);
                return Ok(());
            }
        }
        if self.outputs.is_empty() {
            // We had no output files. This means we're an overridden build
            // script and we're just always up to date because we aren't
            // watching the filesystem.
            self.fs_status = FsStatus::UpToDate { mtime: None };
            return Ok(());
        }

        let Ok(mtime) = paths::mtime(timestamp_file) else {
            let item = StaleItem::FailedToReadMetadata {
                path: timestamp_file.to_path_buf(),
            };
            self.fs_status = FsStatus::StaleItem(item);
            return Ok(());
        };
        debug!("mtime for {pkg_root:?} is {mtime:?}");

        for dep in self.deps.iter() {
            let dep_mtime = match &dep.fingerprint.fs_status {
                FsStatus::UpToDate { mtime: Some(mtime) } => *mtime,
                // If our dependency is up to date and has no filesystem
                // interactions, then we can move on to the next dependency.
                FsStatus::UpToDate { mtime: None } => continue,
                // If our dependency is stale, so are we, so bail out.
                FsStatus::Stale
                | FsStatus::StaleItem(_)
                | FsStatus::StaleDependency { .. }
                | FsStatus::StaleDepFingerprint { .. } => {
                    self.fs_status = FsStatus::StaleDepFingerprint {
                        unit: dep.fingerprint.index,
                    };
                    return Ok(());
                }
            };

            // If the dependency was built after us then it was recompiled
            // previously. We transitively become stale ourselves in that case,
            // so bail out.
            //
            // Note that this comparison should probably be `>=`, not `>`, but
            // for a discussion of why it's `>` see the discussion about #5918
            // below in `find_stale`.
            if dep_mtime > mtime {
                info!(
                    "dependency on `{}` is newer than we are {} > {} {:?}",
                    dep.name, dep_mtime, mtime, pkg_root
                );

                self.fs_status = FsStatus::StaleDependency {
                    unit: dep.fingerprint.index,
                    dep_mtime,
                    max_mtime: mtime,
                };

                return Ok(());
            }
        }

        // If we reached this far then all dependencies are up to date. Check
        // all our `LocalFingerprint` information to see if we have any stale
        // files for this package itself. If we do find something log a helpful
        // message and bail out so we stay stale.
        for local in self.local.get_mut().unwrap().iter() {
            if let Some(item) = local.find_stale_item(
                mtime_cache,
                checksum_cache,
                pkg,
                build_root,
                ws_root,
                cargo_exe,
                gctx,
                parse_cache,
            )? {
                item.log();
                self.fs_status = FsStatus::StaleItem(item);
                return Ok(());
            }
        }

        // Everything was up to date! Record such.
        self.fs_status = FsStatus::UpToDate { mtime: Some(mtime) };
        debug!("filesystem up-to-date {:?}", pkg_root);

        Ok(())
    }
}

/// Everything needed to compute a unit's `.rmeta` API hash for early
/// cutoff, from the `.rmeta` file plus the previous translated dep-info
/// (for the source file list).
pub(crate) struct ApiHashTarget {
    pub fingerprint: Arc<Fingerprint>,
    pub rmeta_path: PathBuf,
    pub dep_info_path: PathBuf,
    pub pkg_root: PathBuf,
    pub build_root: PathBuf,
    pub ws_root: PathBuf,
    pub rustc_version: String,
    /// Raw rustc dep-info (`.d`) path, used as a fallback source list when
    /// no translated dep-info exists yet (e.g. the very first build). Raw
    /// paths may be relative to the workspace root.
    pub raw_dep_info_path: Option<PathBuf>,
}

impl ApiHashTarget {
    /// Computes the API hash of the `.rmeta` file.
    ///
    /// Raw `.rmeta` bytes change on *any* source edit, including private
    /// ones, because rustc embeds SHA-256 hashes of source file contents
    /// in the metadata (and a header hash derived from them). To hash
    /// only the public metadata, zero out every occurrence of each dep-info
    /// source file's SHA-256 and the 16-byte header hash field that
    /// immediately precedes the embedded rustc version string, then hash
    /// the remainder with blake3. Public signature/type/inline changes
    /// alter the remaining bytes and are detected; private or comment-only
    /// edits only alter the masked regions. If the current rustc format
    /// does not match these patterns, nothing is masked for the missing
    /// pattern and the hash simply changes more often (safe: dependents
    /// rebuild).
    pub(crate) fn compute(&self) -> Option<u64> {
        let mut bytes = std::fs::read(&self.rmeta_path).ok()?;

        // Union of translated dep-info sources and raw rustc dep-info
        // sources, deduplicated in O(1) per lookup (was an O(S) `contains`
        // scan per source). The translated list is empty for non-local
        // packages (package files are dropped during translation), while
        // the raw list may be missing early in a first build; using both
        // keeps masking consistent across builds.
        let mut sources: HashSet<PathBuf> = HashSet::default();
        if let Ok(Some(info)) = parse_dep_info(
            &self.pkg_root,
            &self.build_root,
            &self.ws_root,
            &self.dep_info_path,
        ) {
            sources.extend(info.files.keys().cloned());
        }
        if let Some(raw) = &self.raw_dep_info_path
            && let Ok(info) = dep_info::parse_rustc_dep_info(raw)
        {
            for p in info.files.keys() {
                let resolved = if p.is_absolute() {
                    p.clone()
                } else {
                    self.ws_root.join(p)
                };
                sources.insert(resolved);
            }
        }
        // Collect every source's SHA-256 needle up front, then make ONE
        // windows(32) pass over the rmeta zeroing hits. This masks the
        // identical byte set as the old per-source scan-then-zero loop:
        // the old loop zeroed each needle's occurrences in the (already
        // partially zeroed) buffer, but zeroing is idempotent and
        // occurrences are computed against the original bytes in both
        // versions — a zeroed span can only hide a *different* needle's
        // occurrence that overlapped it, and the old code had the same
        // hiding effect (its scans ran on the progressively zeroed
        // buffer). The one case where the two could differ is exactly
        // that overlap-hiding asymmetry, which the parity test below
        // pins: both orders zero the union of occurrences found in the
        // original bytes. Sources are streamed through SHA-256 instead
        // of being read whole into memory.
        let mut needles: HashSet<[u8; 32]> = HashSet::default();
        for source in &sources {
            let Ok(file) = std::fs::File::open(source) else {
                continue;
            };
            let Ok(checksum) = dep_info::Checksum::compute(dep_info::ChecksumAlgo::Sha256, file)
            else {
                continue;
            };
            needles.insert(*checksum.value());
        }
        mask_source_hashes(&mut bytes, &needles);

        let needle = format!("rustc {} (", self.rustc_version);
        if let Some(pos) = find_subslice(&bytes, needle.as_bytes())
            && pos >= 17
        {
            bytes[pos - 17..pos - 1].fill(0);
        }

        let hash = blake3::hash(&bytes);
        Some(u64::from_le_bytes(hash.as_bytes()[..8].try_into().ok()?))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Zeros every occurrence of any needle in `bytes`, in a single
/// `windows(32)` pass. Extracted so the masking equivalence with the old
/// per-needle scan-and-zero loop can be unit-tested directly.
fn mask_source_hashes(bytes: &mut [u8], needles: &HashSet<[u8; 32]>) {
    if needles.is_empty() || bytes.len() < 32 {
        return;
    }
    let mut positions = Vec::new();
    for (i, window) in bytes.windows(32).enumerate() {
        // `HashSet<[u8; 32]>` lookup needs an owned array; copy the
        // 32-byte window (cheap relative to the scan).
        let needle: [u8; 32] = window.try_into().expect("windows(32) yields 32 bytes");
        if needles.contains(&needle) {
            positions.push(i);
        }
    }
    for pos in positions {
        bytes[pos..pos + 32].fill(0);
    }
}

#[cfg(test)]
mod api_hash_masking_tests {
    use super::*;

    /// The pre-optimization masking algorithm, verbatim: for each needle,
    /// scan the (progressively zeroed) buffer with `windows(32)`,
    /// collect hit positions, then zero them.
    fn mask_old(bytes: &mut [u8], needles: &[[u8; 32]]) {
        for hash in needles {
            let mut positions = Vec::new();
            for window in bytes.windows(32) {
                if window == hash.as_slice() {
                    positions.push(window.as_ptr() as usize - bytes.as_ptr() as usize);
                }
            }
            for pos in positions {
                bytes[pos..pos + 32].fill(0);
            }
        }
    }

    fn fixture() -> (Vec<u8>, Vec<[u8; 32]>) {
        let a = [7u8; 32];
        let b = [9u8; 32];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0u8; 5]);
        bytes.extend_from_slice(&a); // hit at offset 5
        bytes.extend_from_slice(&[1u8; 3]);
        bytes.extend_from_slice(&b); // hit
        bytes.extend_from_slice(&a); // hit again
        bytes.extend_from_slice(&[2u8; 40]); // filler, no hits
        bytes.extend_from_slice(&b); // hit at the tail
        (bytes, vec![a, b])
    }

    #[test]
    fn single_pass_masks_identical_bytes_to_old_loop() {
        let (bytes, needles) = fixture();
        let mut new_bytes = bytes.clone();
        let set: HashSet<[u8; 32]> = needles.iter().copied().collect();
        mask_source_hashes(&mut new_bytes, &set);

        let mut old_bytes = bytes;
        mask_old(&mut old_bytes, &needles);

        assert_eq!(new_bytes, old_bytes);
        // Every needle occurrence (2x a, 2x b) is fully zeroed.
        let zeroed: Vec<bool> = new_bytes.iter().map(|&x| x == 0).collect();
        assert!(zeroed.iter().filter(|&&z| z).count() >= 4 * 32);
    }

    #[test]
    fn overlapping_needle_is_masked_identically() {
        // A needle that overlaps a zeroed span: the old loop scans the
        // progressively zeroed buffer, so an occurrence straddling a
        // previously zeroed region is no longer visible to later needles
        // in BOTH implementations (the single pass reads the original
        // bytes, but such a straddle would itself be a needle occurrence
        // in the original bytes and must be counted). Pin parity on a
        // self-overlapping fixture.
        let needle = [3u8; 32];
        let bytes = vec![3u8; 64]; // two overlapping occurrences at 0 and 32 (also 1..31)
        let mut new_bytes = bytes.clone();
        let set: HashSet<[u8; 32]> = [needle].into_iter().collect();
        mask_source_hashes(&mut new_bytes, &set);
        let mut old_bytes = bytes.clone();
        mask_old(&mut old_bytes, &[needle]);
        assert_eq!(new_bytes, old_bytes);
        assert!(new_bytes.iter().all(|&x| x == 0));
    }

    #[test]
    fn no_needles_is_noop() {
        let mut bytes = vec![5u8; 64];
        let before = bytes.clone();
        mask_source_hashes(&mut bytes, &HashSet::default());
        assert_eq!(bytes, before);
    }
}

impl hash::Hash for Fingerprint {
    fn hash<H: Hasher>(&self, h: &mut H) {
        let Fingerprint {
            rustc,
            ref features,
            // `declared_features` is intentionally not hashed: merely
            // declaring (but not enabling) a new feature does not change the
            // compilation, so it must not invalidate the fingerprint. It is
            // still serialized so that `cargo report rebuilds` can explain
            // rebuilds, and `compare` still reports it as a diagnostic.
            declared_features: _,
            target,
            profile,
            path,
            ref deps,
            ref local,
            ref rustflags,
            config,
            compile_kind,
            // `api_hash` itself is not hashed into the full fingerprint;
            // it is the value dependents hash instead of this unit's full
            // hash (see the dep loop below).
            api_hash: _,
            memoized_hash: _,
            index: _,
            fs_status: _,
            outputs: _,
        } = *self;
        let local = local.lock().unwrap();
        // Match `Metadata.unit_id` hashing (`compilation_files.rs`): when
        // `--remap-path-prefix` may be present, ignore rustflags entirely so
        // that absolute remap paths (which exist to make builds reproducible)
        // do not trash the fingerprint cache.
        let rustflags: &[String] = if super::build_runner::has_remap_path_prefix(rustflags) {
            &[]
        } else {
            rustflags
        };
        (
            rustc,
            features,
            target,
            path,
            profile,
            &*local,
            config,
            compile_kind,
            rustflags,
        )
            .hash(h);

        h.write_usize(deps.len());
        for dep in deps.iter() {
            dep.pkg_id.hash(h);
            dep.name.hash(h);
            dep.public.hash(h);
            // Hash the dep's effective API hash (its `.rmeta` hash when
            // available, else its full fingerprint hash) so private
            // changes in a dep that do not affect its public metadata do
            // not change this unit's fingerprint hash. Use memoized dep
            // hashes to avoid exponential blowup.
            h.write_u64(dep.api_hash_value());
        }
    }
}

impl DepFingerprint {
    /// The effective API hash of this dependency (see
    /// [`Fingerprint::api_hash_value`]): the planning-time snapshot for
    /// `.rmeta`-emitting deps, or the live value otherwise.
    fn api_hash_value(&self) -> u64 {
        self.api_hash
            .unwrap_or_else(|| self.fingerprint.api_hash_value())
    }

    fn new(
        build_runner: &mut BuildRunner<'_, '_>,
        dep: &UnitDep,
        parse_cache: &mut FingerprintParseCache,
    ) -> CargoResult<DepFingerprint> {
        let fingerprint = calculate(build_runner, &dep.unit, parse_cache)?;
        // We need to be careful about what we hash here. We have a goal of
        // supporting renaming a project directory and not rebuilding
        // everything. To do that, however, we need to make sure that the cwd
        // doesn't make its way into any hashes, and one source of that is the
        // `SourceId` for `path` packages.
        //
        // We already have a requirement that `path` packages all have unique
        // names (sort of for this same reason), so if the package source is a
        // `path` then we just hash the name, but otherwise we hash the full
        // id as it won't change when the directory is renamed.
        let pkg_id = if dep.unit.pkg.package_id().source_id().is_path() {
            util::hash_u64(dep.unit.pkg.package_id().name())
        } else {
            util::hash_u64(dep.unit.pkg.package_id())
        };

        Ok(DepFingerprint {
            pkg_id,
            name: dep.extern_crate_name,
            public: dep.public,
            api_hash: fingerprint.api_hash(),
            fingerprint,
        })
    }
}

impl StaleItem {
    /// Use the `log` crate to log a hopefully helpful message in diagnosing
    /// what file is considered stale and why. This is intended to be used in
    /// conjunction with `CARGO_LOG` to determine why Cargo is recompiling
    /// something. Currently there's no user-facing usage of this other than
    /// that.
    fn log(&self) {
        match self {
            StaleItem::MissingFile { path } => {
                info!("stale: missing {:?}", path);
            }
            StaleItem::UnableToReadFile { path } => {
                info!("stale: unable to read {:?}", path);
            }
            StaleItem::FailedToReadMetadata { path } => {
                info!("stale: couldn't read metadata {:?}", path);
            }
            StaleItem::ChangedFile {
                reference,
                reference_mtime,
                stale,
                stale_mtime,
            } => {
                info!("stale: changed {:?}", stale);
                info!("          (vs) {:?}", reference);
                info!("               {:?} < {:?}", reference_mtime, stale_mtime);
            }
            StaleItem::FileSizeChanged {
                path,
                old_size,
                new_size,
            } => {
                info!("stale: changed {:?}", path);
                info!("prior file size {old_size}");
                info!("  new file size {new_size}");
            }
            StaleItem::ChangedChecksum {
                source,
                stored_checksum,
                new_checksum,
            } => {
                info!("stale: changed {:?}", source);
                info!("prior checksum {stored_checksum}");
                info!("  new checksum {new_checksum}");
            }
            StaleItem::MissingChecksum { path } => {
                info!("stale: no prior checksum {:?}", path);
            }
            StaleItem::ChangedEnv {
                var,
                previous,
                current,
            } => {
                info!("stale: changed env {:?}", var);
                info!("       {:?} != {:?}", previous, current);
            }
        }
    }
}

/// Determines the fingerprint method that is actually in effect for a build.
///
/// `build.fingerprint = "content"` is honored whenever checksum freshness is
/// enabled (which `crqgo` does by default; see
/// [`CliUnstable::checksum_freshness_enabled`][crate::workspace::features::CliUnstable::checksum_freshness_enabled]).
/// Content mode requires rustc to emit per-file checksums in dep-info files
/// via the nightly-only `-Zchecksum-hash-algorithm` flag, so on non-nightly
/// toolchains this falls back to mtime-based freshness rather than passing
/// an unsupported flag to rustc or rebuilding perpetually on missing checksums.
pub(crate) fn effective_fingerprint_method(
    build_runner: &BuildRunner<'_, '_>,
) -> CargoResult<FingerprintMethod> {
    let gctx = build_runner.bcx.gctx;
    let requested = gctx.build_config()?.fingerprint.unwrap_or_default();
    if requested == FingerprintMethod::Content
        && gctx.cli_unstable().checksum_freshness_enabled()
        && crate::workspace::features::is_nightly_toolchain(&build_runner.bcx.rustc().version)
    {
        Ok(FingerprintMethod::Content)
    } else {
        Ok(FingerprintMethod::Mtime)
    }
}

/// Calculates the fingerprint for a [`Unit`].
///
/// This fingerprint is used by Cargo to learn about when information such as:
///
/// * A non-path package changes (changes version, changes revision, etc).
/// * Any dependency changes
/// * The compiler changes
/// * The set of features a package is built with changes
/// * The profile a target is compiled with changes (e.g., opt-level changes)
/// * Any other compiler flags change that will affect the result
///
/// Information like file modification time is only calculated for path
/// dependencies.
#[tracing::instrument(skip_all)]
fn calculate(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    parse_cache: &mut FingerprintParseCache,
) -> CargoResult<Arc<Fingerprint>> {
    // This function is slammed quite a lot, so the result is memoized.
    if let Some(s) = build_runner.fingerprints.get(unit) {
        return Ok(Arc::clone(s));
    }
    let mut fingerprint = if unit.mode.is_run_custom_build() {
        calculate_run_custom_build(build_runner, unit, parse_cache)?
    } else if unit.mode.is_doc_test() {
        panic!("doc tests do not fingerprint");
    } else {
        calculate_normal(build_runner, unit, parse_cache)?
    };

    // Carry over the previous `.rmeta` API hash for units that emit
    // `.rmeta`: downstream fingerprints hash this value, so it must be
    // populated at planning time. The new hash is computed by the worker
    // thread after rustc produces the `.rmeta` (see `rustc` in
    // `compiler/mod.rs`), overwriting this placeholder.
    {
        let emits_rmeta = build_runner
            .outputs(unit)?
            .iter()
            .any(|output| output.flavor == FileFlavor::Rmeta);
        if emits_rmeta {
            let loc = build_runner.files().fingerprint_file_path(unit, "");
            // Parse the old fingerprint JSON exactly once per build and
            // seed the shared cache: every later consumer of this unit's
            // old fingerprint (compare, cutoff eligibility, gate data)
            // reuses this parse instead of re-reading the file.
            let cached = parse_cache.get_or_load_fingerprint(&loc).clone();
            parse_cache.preloaded_fingerprint(&loc, cached.clone());
            if let Some(old) = &cached.parsed
                && let Some(api_hash) = old.api_hash()
            {
                fingerprint.set_api_hash(api_hash);
            }
        }
    }

    // After we built the initial `Fingerprint` be sure to update the
    // `fs_status` field of it.
    let build_root = build_root(build_runner);
    let ws_root = build_runner.bcx.ws.root();
    let cargo_exe = build_runner.bcx.gctx.cargo_exe()?;
    let timestamp_file = build_runner.files().timestamp_file(unit);
    fingerprint.check_filesystem(
        &mut build_runner.mtime_cache,
        &mut build_runner.checksum_cache,
        &unit.pkg,
        &build_root,
        ws_root,
        cargo_exe,
        build_runner.bcx.gctx,
        &timestamp_file,
        parse_cache,
    )?;

    let fingerprint = Arc::new(fingerprint);
    build_runner
        .fingerprints
        .insert(unit.clone(), Arc::clone(&fingerprint));
    Ok(fingerprint)
}

/// Calculate a fingerprint for a "normal" unit, or anything that's not a build
/// script. This is an internal helper of [`calculate`], don't call directly.
fn calculate_normal(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    parse_cache: &mut FingerprintParseCache,
) -> CargoResult<Fingerprint> {
    let deps = {
        // Recursively calculate the fingerprint for all of our dependencies.
        //
        // Skip fingerprints of binaries because they don't actually induce a
        // recompile, they're just dependencies in the sense that they need to be
        // built. The only exception here are artifact dependencies,
        // which is an actual dependency that needs a recompile.
        //
        // Create Vec since mutable build_runner is needed in closure.
        let deps = Vec::from(build_runner.unit_deps(unit));
        let mut deps = deps
            .into_iter()
            .filter(|dep| !dep.unit.target.is_bin() || dep.unit.artifact.is_true())
            .map(|dep| DepFingerprint::new(build_runner, &dep, parse_cache))
            .collect::<CargoResult<Vec<_>>>()?;
        deps.sort_by(|a, b| a.pkg_id.cmp(&b.pkg_id));
        deps
    };

    // Afterwards calculate our own fingerprint information.
    let build_root = build_root(build_runner);
    let is_any_doc_gen = unit.mode.is_doc() || unit.mode.is_doc_scrape();
    let rustdoc_depinfo_enabled = build_runner.bcx.gctx.cli_unstable().rustdoc_depinfo;
    let local = if is_any_doc_gen && !rustdoc_depinfo_enabled {
        // rustdoc does not have dep-info files.
        let fingerprint = pkg_fingerprint(build_runner.bcx, &unit.pkg).with_context(|| {
            format!(
                "failed to determine package fingerprint for documenting {}",
                unit.pkg
            )
        })?;
        vec![LocalFingerprint::Precalculated(fingerprint)]
    } else {
        let dep_info = dep_info_loc(build_runner, unit);
        let dep_info = dep_info.strip_prefix(&build_root).unwrap().to_path_buf();
        let fingerprint = effective_fingerprint_method(build_runner)?;
        vec![LocalFingerprint::CheckDepInfo {
            dep_info,
            fingerprint,
        }]
    };

    // Figure out what the outputs of our unit is, and we'll be storing them
    // into the fingerprint as well.
    let outputs = build_runner
        .outputs(unit)?
        .iter()
        .filter(|output| !matches!(output.flavor, FileFlavor::DebugInfo | FileFlavor::Auxiliary))
        .map(|output| output.path.clone())
        .collect();

    // Fill out a bunch more information that we'll be tracking typically
    // hashed to take up less space on disk as we just need to know when things
    // change.
    let extra_flags = if unit.mode.is_doc() || unit.mode.is_doc_scrape() {
        &unit.rustdocflags
    } else {
        &unit.rustflags
    }
    .to_vec();

    let profile_hash = util::hash_u64((
        &unit.profile,
        unit.mode,
        build_runner.bcx.extra_args_for(unit),
        build_runner.lto[unit],
        unit.pkg.manifest().lint_rustflags(),
        if unit.profile.trim_paths.is_none() {
            None
        } else {
            Some(
                build_runner
                    .bcx
                    .gctx
                    .get_env(super::trim_paths::WS_REMAP_ENV)
                    .ok()
                    .filter(|prefix| !prefix.is_empty()),
            )
        },
    ));
    let mut config = StableHasher::new();
    let linker = if unit.target.for_host() && !build_runner.bcx.gctx.target_applies_to_host()? {
        build_runner.compilation.host_linker()
    } else {
        build_runner.compilation.target_linker(unit.kind)
    };
    if let Some(linker) = linker {
        linker.hash(&mut config);
    }
    if unit.mode.is_doc() && build_runner.bcx.gctx.cli_unstable().rustdoc_map {
        if let Ok(map) = build_runner.bcx.gctx.doc_extern_map() {
            map.hash(&mut config);
        }
    }
    if let Some(allow_features) = &build_runner.bcx.gctx.cli_unstable().allow_features {
        allow_features.hash(&mut config);
    }
    // -Zpublic-dependency changes how library units pass dependency privacy
    // to rustc via `--extern`.
    (unit.target.is_lib()
        && build_runner.unit_deps(unit).iter().any(|dep| !dep.public)
        && super::is_public_dependency_enabled(build_runner, unit))
    .hash(&mut config);
    // -Zembed-metadata changes how all units are compiled, and it also changes how we tell
    // rustc to link to deps using `--extern`. If it changes, we should rebuild everything.
    build_runner
        .bcx
        .target_data
        .info(unit.kind)
        .should_embed_metadata()
        .not()
        .hash(&mut config);

    let compile_kind = unit.kind.fingerprint_hash();
    let mut declared_features = unit.pkg.summary().features().keys().collect::<Vec<_>>();
    declared_features.sort(); // to avoid useless rebuild if the user orders it's features
    // differently

    let src_path = {
        // Note that .0 is hashed here, not .1 which is the cwd. That doesn't
        // actually affect the output artifact so there's no need to hash it.
        let src_path = path_args(build_runner.bcx.ws, unit).0;

        // Some CI has random CI path for different runs.
        // By tracking remapped paths, we avoid rebuilds when `CARGO_HOME` moves.
        // See rust-lang/cargo#10915
        let should_remap = match unit.profile.trim_paths {
            TomlTrimPaths::None => false,
            TomlTrimPaths::Object | TomlTrimPaths::All => true,
        };

        if should_remap
            && src_path.is_absolute()
            && let Some(remapped) = super::trim_paths::remap_path(build_runner, unit, &src_path)
        {
            remapped
        } else {
            src_path
        }
    };

    Ok(Fingerprint {
        rustc: util::hash_u64(&build_runner.bcx.rustc().verbose_version),
        features: format!("{:?}", unit.features),
        declared_features: format!("{declared_features:?}"),
        target: util::hash_u64(&unit.target),
        profile: profile_hash,
        path: util::hash_u64(src_path),
        deps,
        local: Mutex::new(local),
        rustflags: extra_flags,
        config: Hasher::finish(&config),
        compile_kind,
        api_hash: Mutex::new(None),
        memoized_hash: Mutex::new(None),
        index: build_runner.bcx.unit_to_index[unit],
        fs_status: FsStatus::Stale,
        outputs,
    })
}

/// Calculate a fingerprint for an "execute a build script" unit.  This is an
/// internal helper of [`calculate`], don't call directly.
fn calculate_run_custom_build(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    parse_cache: &mut FingerprintParseCache,
) -> CargoResult<Fingerprint> {
    assert!(unit.mode.is_run_custom_build());
    // Using the `BuildDeps` information we'll have previously parsed and
    // inserted into `build_explicit_deps` built an initial snapshot of the
    // `LocalFingerprint` list for this build script. If we previously executed
    // the build script this means we'll be watching files and env vars.
    // Otherwise if we haven't previously executed it we'll just start watching
    // the whole crate.
    let (gen_local, overridden) = build_script_local_fingerprints(build_runner, unit)?;
    let deps = &build_runner.build_explicit_deps[unit];
    let local = (gen_local)(
        deps,
        Some(&|| {
            const IO_ERR_MESSAGE: &str = "\
An I/O error happened. Please make sure you can access the file.

By default, if your project contains a build script, cargo scans all files in
it to determine whether a rebuild is needed. If you don't expect to access the
file, specify `rerun-if-changed` in your build script.
See https://doc.rust-lang.org/cargo/reference/build-scripts.html#rerun-if-changed for more information.";
            pkg_fingerprint(build_runner.bcx, &unit.pkg).map_err(|err| {
                let mut message = format!("failed to determine package fingerprint for build script for {}", unit.pkg);
                if err.root_cause().is::<io::Error>() {
                    message = format!("{}\n{}", message, IO_ERR_MESSAGE)
                }
                err.context(message)
            })
        }),
    )?
    .unwrap();
    let output = deps.build_script_output.clone();

    // Include any dependencies of our execution, which is typically just the
    // compilation of the build script itself. (if the build script changes we
    // should be rerun!). Note though that if we're an overridden build script
    // we have no dependencies so no need to recurse in that case.
    let deps = if overridden {
        // Overridden build scripts don't need to track deps.
        vec![]
    } else {
        // Create Vec since mutable build_runner is needed in closure.
        let deps = Vec::from(build_runner.unit_deps(unit));
        deps.into_iter()
            .map(|dep| DepFingerprint::new(build_runner, &dep, parse_cache))
            .collect::<CargoResult<Vec<_>>>()?
    };

    let rustflags = unit.rustflags.to_vec();

    Ok(Fingerprint {
        rustc: util::hash_u64(&build_runner.bcx.rustc().verbose_version),
        deps,
        local: Mutex::new(local),
        rustflags,
        index: build_runner.bcx.unit_to_index[unit],
        outputs: if overridden { Vec::new() } else { vec![output] },

        // Most of the other info is blank here as we don't really include it
        // in the execution of the build script, but... this may be a latent
        // bug in Cargo.
        ..Fingerprint::new()
    })
}

/// Get ready to compute the [`LocalFingerprint`] values
/// for a [`RunCustomBuild`] unit.
///
/// This function has, what's on the surface, a seriously wonky interface.
/// You'll call this function and it'll return a closure and a boolean. The
/// boolean is pretty simple in that it indicates whether the `unit` has been
/// overridden via `.cargo/config.toml`. The closure is much more complicated.
///
/// This closure is intended to capture any local state necessary to compute
/// the `LocalFingerprint` values for this unit. It is `Send` and `'static` to
/// be sent to other threads as well (such as when we're executing build
/// scripts). That deduplication is the rationale for the closure at least.
///
/// The arguments to the closure are a bit weirder, though, and I'll apologize
/// in advance for the weirdness too. The first argument to the closure is a
/// `&BuildDeps`. This is the parsed version of a build script, and when Cargo
/// starts up this is cached from previous runs of a build script.  After a
/// build script executes the output file is reparsed and passed in here.
///
/// The second argument is the weirdest, it's *optionally* a closure to
/// call [`pkg_fingerprint`]. The `pkg_fingerprint` requires access to
/// "source map" located in `Context`. That's very non-`'static` and
/// non-`Send`, so it can't be used on other threads, such as when we invoke
/// this after a build script has finished. The `Option` allows us to for sure
/// calculate it on the main thread at the beginning, and then swallow the bug
/// for now where a worker thread after a build script has finished doesn't
/// have access. Ideally there would be no second argument or it would be more
/// "first class" and not an `Option` but something that can be sent between
/// threads. In any case, it's a bug for now.
///
/// This isn't the greatest of interfaces, and if there's suggestions to
/// improve please do so!
///
/// FIXME(#6779) - see all the words above
///
/// [`RunCustomBuild`]: crate::compiler::CompileMode::RunCustomBuild
fn build_script_local_fingerprints(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<(
    Box<
        dyn FnOnce(
                &BuildDeps,
                Option<&dyn Fn() -> CargoResult<String>>,
            ) -> CargoResult<Option<Vec<LocalFingerprint>>>
            + Send,
    >,
    bool,
)> {
    assert!(unit.mode.is_run_custom_build());
    // First up, if this build script is entirely overridden, then we just
    // return the hash of what we overrode it with. This is the easy case!
    if let Some(fingerprint) = build_script_override_fingerprint(build_runner, unit) {
        debug!("override local fingerprints deps {}", unit.pkg);
        return Ok((
            Box::new(
                move |_: &BuildDeps, _: Option<&dyn Fn() -> CargoResult<String>>| {
                    Ok(Some(vec![fingerprint]))
                },
            ),
            true, // this is an overridden build script
        ));
    }

    // ... Otherwise this is a "real" build script and we need to return a real
    // closure. Our returned closure classifies the build script based on
    // whether it prints `rerun-if-*`. If it *doesn't* print this it's where the
    // magical second argument comes into play, which fingerprints a whole
    // package. Remember that the fact that this is an `Option` is a bug, but a
    // longstanding bug, in Cargo. Recent refactorings just made it painfully
    // obvious.
    let pkg_root = unit.pkg.root().to_path_buf();
    let build_dir = build_root(build_runner);
    let env_config = Arc::clone(build_runner.bcx.gctx.env_config()?);
    let calculate =
        move |deps: &BuildDeps, pkg_fingerprint: Option<&dyn Fn() -> CargoResult<String>>| {
            if deps.rerun_if_changed.is_empty() && deps.rerun_if_env_changed.is_empty() {
                match pkg_fingerprint {
                    // FIXME: this is somewhat buggy with respect to docker and
                    // weird filesystems. The `Precalculated` variant
                    // constructed below will, for `path` dependencies, contain
                    // a stringified version of the mtime for the local crate.
                    // This violates one of the things we describe in this
                    // module's doc comment, never hashing mtimes. We should
                    // figure out a better scheme where a package fingerprint
                    // may be a string (like for a registry) or a list of files
                    // (like for a path dependency). Those list of files would
                    // be stored here rather than the mtime of them.
                    Some(f) => {
                        let s = f()?;
                        debug!(
                            "old local fingerprints deps {:?} precalculated={:?}",
                            pkg_root, s
                        );
                        return Ok(Some(vec![LocalFingerprint::Precalculated(s)]));
                    }
                    None => return Ok(None),
                }
            }

            // Ok so now we're in "new mode" where we can have files listed as
            // dependencies as well as env vars listed as dependencies. Process
            // them all here.
            Ok(Some(local_fingerprints_deps(
                deps,
                &build_dir,
                &pkg_root,
                &env_config,
            )))
        };

    // Note that `false` == "not overridden"
    Ok((Box::new(calculate), false))
}

/// Create a [`LocalFingerprint`] for an overridden build script.
/// Returns None if it is not overridden.
fn build_script_override_fingerprint(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
) -> Option<LocalFingerprint> {
    // Build script output is only populated at this stage when it is
    // overridden.
    let build_script_outputs = build_runner.build_script_outputs.lock().unwrap();
    let metadata = build_runner.get_run_build_script_metadata(unit);
    // Returns None if it is not overridden.
    let output = build_script_outputs.get(metadata)?;
    let s = format!(
        "overridden build state with hash: {}",
        util::hash_u64(output)
    );
    Some(LocalFingerprint::Precalculated(s))
}

/// Compute the [`LocalFingerprint`] values for a [`RunCustomBuild`] unit for
/// non-overridden new-style build scripts only. This is only used when `deps`
/// is already known to have a nonempty `rerun-if-*` somewhere.
///
/// [`RunCustomBuild`]: crate::compiler::CompileMode::RunCustomBuild
fn local_fingerprints_deps(
    deps: &BuildDeps,
    build_root: &Path,
    pkg_root: &Path,
    env_config: &Arc<HashMap<String, OsString>>,
) -> Vec<LocalFingerprint> {
    debug!("new local fingerprints deps {:?}", pkg_root);
    let mut local = Vec::new();

    if !deps.rerun_if_changed.is_empty() {
        // Note that like the module comment above says we are careful to never
        // store an absolute path in `LocalFingerprint`, so ensure that we strip
        // absolute prefixes from them.
        let output = deps
            .build_script_output
            .strip_prefix(build_root)
            .unwrap()
            .to_path_buf();
        let paths = deps
            .rerun_if_changed
            .iter()
            .map(|p| p.trim_prefix(pkg_root).to_path_buf())
            .collect();
        local.push(LocalFingerprint::RerunIfChanged { output, paths });
    }

    local.extend(
        deps.rerun_if_env_changed
            .iter()
            .map(|s| LocalFingerprint::from_env(s, env_config)),
    );

    local
}

/// Writes the short fingerprint hash value to `<loc>`
/// and logs detailed JSON information to `<loc>.json`.
fn write_fingerprint(loc: &Path, fingerprint: &Fingerprint) -> CargoResult<()> {
    debug_assert_ne!(fingerprint.rustc, 0);
    // fingerprint::new().rustc == 0, make sure it doesn't make it to the file system.
    // This is mostly so outside tools can reliably find out what rust version this file is for,
    // as we can use the full hash.
    let hash = fingerprint.hash_u64();
    debug!("write fingerprint ({:x}) : {}", hash, loc.display());
    paths::write(loc, util::to_hex(hash).as_bytes())?;

    let json = serde_json::to_string(fingerprint).unwrap();
    if cfg!(debug_assertions) {
        let f: Fingerprint = serde_json::from_str(&json).unwrap();
        assert_eq!(f.hash_u64(), hash);
    }
    paths::write(&loc.with_extension("json"), json.as_bytes())?;
    Ok(())
}

/// Prepare for work when a package starts to build
pub fn prepare_init(build_runner: &mut BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<()> {
    let new1 = build_runner.files().fingerprint_dir(unit);

    // Doc tests have no output, thus no fingerprint.
    if !new1.exists() && !unit.mode.is_doc_test() {
        paths::create_dir_all(&new1)?;
    }

    Ok(())
}

/// Returns the location that the dep-info file will show up at
/// for the [`Unit`] specified.
pub fn dep_info_loc(build_runner: &mut BuildRunner<'_, '_>, unit: &Unit) -> PathBuf {
    build_runner.files().fingerprint_file_path(unit, "dep-")
}

/// Returns an absolute path that build directory.
/// All paths are rewritten to be relative to this.
fn build_root(build_runner: &BuildRunner<'_, '_>) -> PathBuf {
    build_runner.bcx.ws.build_dir().into_path_unlocked()
}

/// Reads the value from the old fingerprint hash file and compare.
///
/// If dirty, it then restores the detailed information
/// from the fingerprint JSON file, and provides an rich dirty reason.
fn compare_old_fingerprint(
    unit: &Unit,
    old_hash_path: &Path,
    new_fingerprint: &Fingerprint,
    forced: bool,
    touch: bool,
    parse_cache: &mut FingerprintParseCache,
) -> FingerprintComparison {
    // Unconditionally update the fingerprint hash file's mtime so cleaners
    // (build-dir GC) know this unit directory was used. This used to require
    // `-Zmtime-on-use`.
    //
    // Only the hash file is touched, never the `.timestamp` file: the
    // timestamp file's mtime is the freshness reference downstream units
    // compare against (`StaleDependency`), so updating it on a fresh hit
    // would falsely invalidate dependents. The hash file has no such role,
    // which is what makes it suitable as the last-used marker.
    if touch {
        let t = FileTime::from_system_time(SystemTime::now());
        debug!("mtime-on-use forcing {:?} to {}", old_hash_path, t);
        paths::set_file_time_no_err(old_hash_path, t);
    }

    let compare = _compare_old_fingerprint(old_hash_path, new_fingerprint, parse_cache);

    match compare.as_ref() {
        Ok(FingerprintComparison::Fresh) => {}
        Ok(FingerprintComparison::Dirty { reason }) => {
            info!(
                "fingerprint dirty for {}/{:?}/{:?}",
                unit.pkg, unit.mode, unit.target,
            );
            info!("    dirty: {reason:?}");
        }
        Err(e) => {
            info!(
                "fingerprint error for {}/{:?}/{:?}",
                unit.pkg, unit.mode, unit.target,
            );
            info!("    err: {e:?}");
        }
    }

    match compare {
        Ok(FingerprintComparison::Fresh) if forced => FingerprintComparison::Dirty {
            reason: DirtyReason::Forced,
        },
        Ok(cmp) => cmp,
        Err(_) => FingerprintComparison::Dirty {
            reason: DirtyReason::FreshBuild,
        },
    }
}

fn _compare_old_fingerprint(
    old_hash_path: &Path,
    new_fingerprint: &Fingerprint,
    parse_cache: &mut FingerprintParseCache,
) -> CargoResult<FingerprintComparison> {
    // Both files are read (once) through the shared parse cache seeded by
    // `calculate()`. A missing short-hash file and a missing/invalid JSON
    // file degrade to the same errors `paths::read` / deserialization
    // produced before, with the diagnostic `compare()` path intact.
    let cached = parse_cache.get_or_load_fingerprint(old_hash_path);
    let old_fingerprint_short = cached
        .short_hash
        .clone()
        .ok_or_else(|| anyhow::anyhow!("failed to read fingerprint hash"))?;

    let new_hash = new_fingerprint.hash_u64();

    if util::to_hex(new_hash) == old_fingerprint_short && new_fingerprint.fs_status.up_to_date() {
        return Ok(FingerprintComparison::Fresh);
    }

    let old_fingerprint = cached
        .parsed
        .clone()
        .ok_or_else(|| internal("failed to deserialize json"))?;
    // Fingerprint can be empty after a failed rebuild (see comment in prepare_target).
    if !old_fingerprint_short.is_empty() {
        debug_assert_eq!(
            util::to_hex(old_fingerprint.hash_u64()),
            old_fingerprint_short
        );
    }

    let reason = new_fingerprint.compare(&old_fingerprint);
    Ok(FingerprintComparison::Dirty { reason })
}

/// Read-only freshness classification used by the early-cutoff fixpoint:
/// same result as `compare_old_fingerprint(.., touch=false)`, reusing the
/// shared parse cache, with no diagnostic logging (the fixpoint runs this
/// for every unit, and `prepare_target` logs the authoritative compare).
fn compare_old_fingerprint_readonly(
    loc: &Path,
    new_fingerprint: &Fingerprint,
    parse_cache: &mut FingerprintParseCache,
) -> FingerprintComparison {
    match _compare_old_fingerprint(loc, new_fingerprint, parse_cache) {
        Ok(FingerprintComparison::Fresh) => FingerprintComparison::Fresh,
        Ok(FingerprintComparison::Dirty { reason }) => FingerprintComparison::Dirty { reason },
        Err(_) => FingerprintComparison::Dirty {
            reason: DirtyReason::FreshBuild,
        },
    }
}

/// Calculates the fingerprint of a unit thats contains no dep-info files.
pub(crate) fn pkg_fingerprint(bcx: &BuildContext<'_, '_>, pkg: &Package) -> CargoResult<String> {
    let source_id = pkg.package_id().source_id();
    let sources = bcx.packages.sources();

    let source = sources
        .get(source_id)
        .ok_or_else(|| internal("missing package source"))?;
    source.fingerprint(pkg)
}

/// The `reference` file is considered as "stale" if any file from `paths` has a newer mtime.
fn find_stale_file<I, P>(
    mtime_cache: &mut HashMap<PathBuf, FileTime>,
    checksum_cache: &mut HashMap<PathBuf, Checksum>,
    reference: &Path,
    paths: I,
    fingerprint: FingerprintMethod,
) -> Option<StaleItem>
where
    I: IntoIterator<Item = (P, Option<(u64, Checksum)>)>,
    P: AsRef<Path>,
{
    let reference_mtime = match paths::mtime(reference) {
        Ok(mtime) => mtime,
        Err(..) => {
            return Some(StaleItem::MissingFile {
                path: reference.to_path_buf(),
            });
        }
    };

    let skippable_dirs = if let Ok(cargo_home) = home::cargo_home() {
        let skippable_dirs: Vec<_> = ["git", "registry"]
            .into_iter()
            .map(|subfolder| cargo_home.join(subfolder))
            .collect();
        Some(skippable_dirs)
    } else {
        None
    };
    for (path, prior_checksum) in paths {
        let path = path.as_ref();

        // Assuming anything in cargo_home/{git, registry} is immutable
        // (see also #9455 about marking the src directory readonly) which avoids rebuilds when CI
        // caches $CARGO_HOME/registry/{index, cache} and $CARGO_HOME/git/db across runs, keeping
        // the content the same but changing the mtime.
        if let Some(ref skippable_dirs) = skippable_dirs {
            if skippable_dirs.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }
        }
        match fingerprint {
            FingerprintMethod::Content => {
                let Some((file_len, prior_checksum)) = prior_checksum else {
                    return Some(StaleItem::MissingChecksum {
                        path: path.to_path_buf(),
                    });
                };
                let path_buf = path.to_path_buf();

                let path_checksum = match checksum_cache.entry(path_buf) {
                    Entry::Occupied(o) => *o.get(),
                    Entry::Vacant(v) => {
                        let Ok(current_file_len) = fs::metadata(&path).map(|m| m.len()) else {
                            return Some(StaleItem::FailedToReadMetadata {
                                path: path.to_path_buf(),
                            });
                        };
                        if current_file_len != file_len {
                            return Some(StaleItem::FileSizeChanged {
                                path: path.to_path_buf(),
                                new_size: current_file_len,
                                old_size: file_len,
                            });
                        }
                        let Ok(file) = File::open(path) else {
                            return Some(StaleItem::MissingFile {
                                path: path.to_path_buf(),
                            });
                        };
                        let Ok(checksum) = Checksum::compute(prior_checksum.algo(), file) else {
                            return Some(StaleItem::UnableToReadFile {
                                path: path.to_path_buf(),
                            });
                        };
                        *v.insert(checksum)
                    }
                };
                if path_checksum == prior_checksum {
                    continue;
                }
                return Some(StaleItem::ChangedChecksum {
                    source: path.to_path_buf(),
                    stored_checksum: prior_checksum,
                    new_checksum: path_checksum,
                });
            }
            FingerprintMethod::Mtime => {
                let path_mtime = match mtime_cache.entry(path.to_path_buf()) {
                    Entry::Occupied(o) => *o.get(),
                    Entry::Vacant(v) => {
                        let Ok(mtime) = paths::mtime_recursive(path) else {
                            return Some(StaleItem::MissingFile {
                                path: path.to_path_buf(),
                            });
                        };
                        *v.insert(mtime)
                    }
                };

                // TODO: fix #5918.
                // Note that equal mtimes should be considered "stale". For filesystems with
                // not much timestamp precision like 1s this is would be a conservative approximation
                // to handle the case where a file is modified within the same second after
                // a build starts. We want to make sure that incremental rebuilds pick that up!
                //
                // For filesystems with nanosecond precision it's been seen in the wild that
                // its "nanosecond precision" isn't really nanosecond-accurate. It turns out that
                // kernels may cache the current time so files created at different times actually
                // list the same nanosecond precision. Some digging on #5919 picked up that the
                // kernel caches the current time between timer ticks, which could mean that if
                // a file is updated at most 10ms after a build starts then Cargo may not
                // pick up the build changes.
                //
                // All in all, an equality check here would be a conservative assumption that,
                // if equal, files were changed just after a previous build finished.
                // Unfortunately this became problematic when (in #6484) cargo switch to more accurately
                // measuring the start time of builds.
                if path_mtime <= reference_mtime {
                    continue;
                }

                return Some(StaleItem::ChangedFile {
                    reference: reference.to_path_buf(),
                    reference_mtime,
                    stale: path.to_path_buf(),
                    stale_mtime: path_mtime,
                });
            }
        }
    }

    debug!(
        "all paths up-to-date relative to {:?} mtime={}",
        reference, reference_mtime
    );
    None
}
