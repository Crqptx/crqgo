//! Tests for ephemeral builds (`--ephemeral` / `build.ephemeral`), thin
//! post-link pruning (`--thin` / `build.thin`), and build-dir garbage
//! collection (`cache.global-clean.max-build-dir-age`).

use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::path::PathBuf;

use cargo_test_support::registry::Package;
use cargo_test_support::{paths, prelude::*, project, project_in, str};

use crate::prelude::*;

// Local copies of the assert helpers also used by `build_dir.rs` (they are
// module-private there).
#[track_caller]
fn assert_exists(path: &PathBuf) {
    assert!(
        path.exists(),
        "Expected `{}` to exist but was not found.",
        path.display()
    );
}

#[track_caller]
fn assert_not_exists(path: &PathBuf) {
    assert!(
        !path.exists(),
        "Expected `{}` to NOT exist but was found.",
        path.display()
    );
}

#[track_caller]
fn assert_exists_patterns_with_base_dir(base: &PathBuf, patterns: &[&str]) {
    let root = base.to_str().unwrap();
    let p: Vec<_> = patterns.iter().map(|p| format!("{root}/{p}")).collect();
    let p: Vec<&str> = p.iter().map(|v| v.as_str()).collect();
    for pattern in p {
        let mut z = glob::glob(pattern).unwrap();
        assert!(
            z.next().is_some(),
            "Expected `{pattern}` to match existing file but was not found.",
        );
    }
}

#[cargo_test]
fn ephemeral_leaves_only_final_artifacts() {
    let p = project().file("src/main.rs", "fn main() {}").build();

    p.cargo("build --ephemeral").run();

    // Final binaries are uplifted into the artifact directory as usual.
    assert_exists_patterns_with_base_dir(&p.root(), &[&format!("target/debug/foo{EXE_SUFFIX}")]);

    // No intermediate build or incremental directories remain in target.
    assert_not_exists(&p.root().join("target/debug/build"));
    assert_not_exists(&p.root().join("target/debug/incremental"));

    // The ephemeral build directory itself was cleaned up, even though it
    // lived under CARGO_HOME (for same-filesystem shared storage).
    let tmp_root = paths::cargo_home().join("tmp");
    if tmp_root.exists() {
        for entry in fs::read_dir(&tmp_root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.starts_with("ephemeral-"),
                "ephemeral build directory left behind: {}",
                entry.path().display()
            );
        }
    }
}

#[cargo_test]
fn thin_pruning_removes_dep_info_but_stays_fresh() {
    let p = project().file("src/lib.rs", "pub fn foo() {}").build();

    p.cargo("build").run();

    // The raw rustc dep-info `.d` file in the unit output directory is
    // pruned in thin mode (the default)...
    assert_eq!(p.glob("target/debug/build/foo/*/out/*.d").count(), 0);

    // ...but the translated binary dep-info used for freshness tracking
    // is retained in the fingerprint directory.
    assert!(p.glob("target/debug/build/foo/*/fingerprint/dep-*").count() >= 1);

    // A second build is fresh (no recompilation): pruning did not affect
    // rebuild detection.
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn build_dir_gc_sweeps_stale_meta_dirs() {
    let p = project().file("src/lib.rs", "pub fn foo() {}").build();

    p.cargo("build").run();
    p.cargo("build --release").run();

    let stale_meta: PathBuf = p
        .glob("target/debug/build/foo/*")
        .map(Result::unwrap)
        .next()
        .unwrap();
    let fresh_meta: PathBuf = p
        .glob("target/release/build/foo/*")
        .map(Result::unwrap)
        .next()
        .unwrap();

    // Age the debug unit directory (and a fake stale incremental entry)
    // beyond the GC horizon; the release one stays recent.
    let fifteen_days = -(15 * 24 * 3600);
    stale_meta.move_in_time(|_, _| (fifteen_days, 0));

    let stale_incremental = p.root().join("target/debug/incremental/foo-stale");
    fs::create_dir_all(&stale_incremental).unwrap();
    fs::write(stale_incremental.join("session.bin"), "").unwrap();
    stale_incremental.move_in_time(|_, _| (fifteen_days, 0));

    p.cargo("clean gc --max-build-dir-age=7days")
        .arg("-Zgc")
        .masquerade_as_nightly_cargo(&["gc"])
        .run();

    assert_not_exists(&stale_meta);
    assert_not_exists(&stale_incremental);
    assert_exists(&fresh_meta);
}

#[cargo_test]
fn ephemeral_ignored_when_build_dir_configured() {
    let p = project()
        .file("src/main.rs", "fn main() {}")
        .file(
            ".cargo/config.toml",
            r#"
            [build]
            build-dir = "build-dir"
            "#,
        )
        .build();

    p.cargo("build --ephemeral")
        .with_stderr_data(str![[r#"
[WARNING] ignoring `--ephemeral` because `build.build-dir` is explicitly configured
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // The explicitly configured build directory wins and persists.
    assert_exists_patterns_with_base_dir(
        &p.root(),
        &[&format!("build-dir/debug/build/foo/*/out/foo{EXE_SUFFIX}")],
    );
}

fn storage_objects() -> Vec<PathBuf> {
    let objects = paths::cargo_home().join("storage/v1/objects");
    if !objects.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for shard in fs::read_dir(&objects).unwrap() {
        let shard = shard.unwrap().path();
        if shard.is_dir() {
            for entry in fs::read_dir(&shard).unwrap() {
                let entry = entry.unwrap().path();
                if entry.is_file() {
                    out.push(entry);
                }
            }
        }
    }
    out.sort();
    out
}

fn storage_index_entries() -> Vec<PathBuf> {
    let index = paths::cargo_home().join("storage/v1/index");
    if !index.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for shard in fs::read_dir(&index).unwrap() {
        let shard = shard.unwrap().path();
        if shard.is_dir() {
            for entry in fs::read_dir(&shard).unwrap() {
                let entry = entry.unwrap().path();
                if entry.is_file() {
                    out.push(entry);
                }
            }
        }
    }
    out.sort();
    out
}

/// Ephemeral builds must not dedup: hashing/relinking outputs into
/// shared storage for a temp tree that is deleted on exit is pure
/// waste. CAS restore *into* an ephemeral build must still fire.
#[cargo_test]
fn ephemeral_build_skips_dedup_but_restores_from_cas() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let make = |dir: &str| {
        project_in(dir)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"

                [profile.dev]
                trim-paths = "object"
                "#,
            )
            .file("src/main.rs", "fn main() { bar::foo(); }")
            .build()
    };

    // Populate shared storage with a normal (non-ephemeral) build.
    let a = make("eph-a");
    a.cargo("build").run();
    let objects_after_populate = storage_objects();
    let index_after_populate = storage_index_entries();
    assert!(
        !objects_after_populate.is_empty() && !index_after_populate.is_empty(),
        "normal build must populate shared storage"
    );

    // An ephemeral build in a second workspace (same CARGO_HOME, trim-
    // paths on so the CAS key matches) restores `bar` from CAS...
    let b = make("eph-b");
    let mut cmd = b.cargo("build --ephemeral");
    let out = cmd.run();
    assert_eq!(out.code, Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("restored from cache"),
        "expected CAS restore into ephemeral build:\n{stderr}"
    );

    // ...and must not index anything new: no new objects or CAS index
    // entries beyond what the populating build wrote. (Manifest
    // bookkeeping aside, dedup would have written fresh unit-output /
    // index objects for the ephemeral units.)
    // The ephemeral build still writes its build manifest (one new
    // object: the manifest JSON, referenced from build-index). Dedup
    // would additionally have written unit-output/member objects and a
    // CAS index entry. Assert the only new object is the manifest.
    let new_objects: Vec<_> = storage_objects()
        .into_iter()
        .filter(|p| !objects_after_populate.contains(p))
        .collect();
    assert_eq!(
        new_objects.len(),
        1,
        "ephemeral build must not dedup; expected only the build-manifest object as new, got {new_objects:?}"
    );
    {
        let contents = fs::read_to_string(&new_objects[0]).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&contents).unwrap();
        assert!(
            manifest.get("unit_outputs").is_some(),
            "the single new object must be the build manifest, got: {contents}"
        );
    }
    assert_eq!(
        storage_index_entries(),
        index_after_populate,
        "ephemeral build must not write CAS index entries"
    );

    // Final binaries are still uplifted into the artifact directory.
    assert_exists(&b.root().join(format!("target/debug/foo{EXE_SUFFIX}")));
}
