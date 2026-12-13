//! Tests for ephemeral builds (`--ephemeral` / `build.ephemeral`), thin
//! post-link pruning (`--thin` / `build.thin`), and build-dir garbage
//! collection (`cache.global-clean.max-build-dir-age`).

use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::path::PathBuf;

use cargo_test_support::{paths, prelude::*, project, str};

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
