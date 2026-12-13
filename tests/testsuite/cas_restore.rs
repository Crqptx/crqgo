//! Tests for cross-project CAS restore from shared object storage.
//!
//! A second workspace sharing the same `CARGO_HOME` should be able to
//! restore registry dependency outputs without invoking rustc, when the
//! CAS input key matches.

use std::fs;

use cargo_test_support::registry::Package;
use cargo_test_support::{Project, paths, prelude::*, project_in};

use crate::prelude::*;

fn workspace_project(dir: &str, trim_paths: bool) -> Project {
    let profile = if trim_paths {
        "[profile.dev]\ntrim-paths = \"object\"\n"
    } else {
        ""
    };
    // Distinct roots per workspace: the CAS key mixes in the workspace
    // root when trim-paths is off, so the workspaces must actually differ.
    project_in(dir)
        .file(
            "Cargo.toml",
            &format!(
                r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"

                {profile}"#
            ),
        )
        .file("src/main.rs", "fn main() { bar::foo(); }")
        .build()
}

fn run_with_analysis(p: &Project) -> String {
    let mut cmd = p.cargo("build");
    cmd.env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
        .arg("-Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"]);
    let out = cmd.run();
    assert_eq!(out.code, Some(0));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read_all_logs() -> String {
    let log_dir = paths::log_dir();
    let mut logs = String::new();
    if log_dir.exists() {
        for entry in fs::read_dir(&log_dir).unwrap() {
            let entry = entry.unwrap();
            if entry.path().extension().is_some_and(|e| e == "jsonl") {
                logs.push_str(&fs::read_to_string(entry.path()).unwrap());
            }
        }
    }
    logs
}

fn rlib_bytes(p: &Project) -> Vec<u8> {
    let path = p
        .glob("target/debug/build/bar/*/out/libbar-*.rlib")
        .map(Result::unwrap)
        .next()
        .expect("bar rlib exists");
    fs::read(&path).unwrap()
}

#[cargo_test]
fn restores_across_workspaces_with_trim_paths() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let a = workspace_project("ws-a", true);
    run_with_analysis(&a);

    let b = workspace_project("ws-b", true);
    let stderr = run_with_analysis(&b);

    // The registry dependency was restored rather than recompiled. (A
    // "Compiling bar" progress line still prints for the dirty job, so the
    // restore note and the build-analysis log are the evidence.)
    assert!(
        stderr.contains("(1 restored from cache)"),
        "expected cache restore note in stderr:\n{stderr}"
    );
    assert!(
        read_all_logs().contains("unit-cache-hit"),
        "expected a unit-cache-hit build-analysis log event"
    );

    // Restored artifact is byte-identical to the originally compiled one.
    assert_eq!(rlib_bytes(&a), rlib_bytes(&b));
}

#[cargo_test]
fn misses_across_workspaces_without_trim_paths() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let a = workspace_project("ws-a", false);
    a.cargo("build").run();

    // Without trim-paths, the workspace root is mixed into the CAS key, so
    // a different workspace misses and compiles the dependency itself.
    let b = workspace_project("ws-b", false);
    let mut cmd = b.cargo("build");
    let out = cmd.run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Compiling bar"),
        "expected bar to compile in the other workspace:\n{stderr}"
    );
    assert!(!stderr.contains("restored from cache"));

    // But a fresh build directory in the *same* workspace hits the cache
    // on the next build.
    b.root().join("target").rm_rf();
    let mut cmd = b.cargo("build");
    let out = cmd.run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("(1 restored from cache)"),
        "expected cache restore in the same workspace:\n{stderr}"
    );
}

#[cargo_test]
fn falls_back_when_cas_object_evicted() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let a = workspace_project("ws-a", true);
    a.cargo("build").run();

    // Evict the rlib object from shared storage.
    let rlib = rlib_bytes(&a);
    let hash = blake3::hash(&rlib).to_hex().to_string();
    let object = paths::cargo_home()
        .join("storage/v1/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert!(
        object.exists(),
        "expected CAS object at {}",
        object.display()
    );
    fs::remove_file(&object).unwrap();

    // A clean rebuild falls back to rustc and repopulates the cache.
    a.root().join("target").rm_rf();
    let mut cmd = a.cargo("build");
    let out = cmd.run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Compiling bar"),
        "expected fallback compilation:\n{stderr}"
    );
    assert!(!stderr.contains("restored from cache"));
    assert!(
        object.exists(),
        "expected CAS object to be repopulated at {}",
        object.display()
    );
}

#[cargo_test]
fn restores_reflinked_object_missing_source_falls_back() {
    Package::new("bar3", "0.1.0")
        .file("src/lib.rs", "pub fn foo3() {}")
        .publish();

    let a = workspace_project("ws-a3", true);
    a.change_file(
        "Cargo.toml",
        r#"
                [package]
                name = "foo3"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar3 = "0.1.0"

                [profile.dev]
                trim-paths = "object"
            "#,
    );
    a.change_file("src/main.rs", "fn main() { bar3::foo3(); }");
    // Force hardlinks (the reflink-equivalent trust path on filesystems
    // without reflink support) so the linked-from-storage fast path is
    // exercised deterministically.
    a.cargo("build")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .run();

    // Evict the stored object: restore must NOT silently succeed via the
    // trust fast path when the canonical source object is missing.
    let rlib_path = a
        .glob("target/debug/build/bar3/*/out/libbar3-*.rlib")
        .map(Result::unwrap)
        .next()
        .expect("bar3 rlib exists");
    let rlib = fs::read(&rlib_path).unwrap();
    let hash = blake3::hash(&rlib).to_hex().to_string();
    let object = paths::cargo_home()
        .join("storage/v1/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert!(
        object.exists(),
        "expected CAS object at {}",
        object.display()
    );
    fs::remove_file(&object).unwrap();

    a.root().join("target").rm_rf();
    let mut cmd = a.cargo("build");
    let out = cmd
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .run();
    assert_eq!(out.code, Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Compiling bar3"),
        "expected fallback compilation when source object is missing:\n{stderr}"
    );
}

// Same-size corruption with a bumped mtime must trip the stamp. The
// fixture rlib is padded past SMALL_OBJECT_HASH_THRESHOLD (64 KiB,
// shared_storage.rs) and asserted in-test, so neither the size half of
// the stamp nor the small-object re-hash threshold can explain the
// fallback: only the mtime mismatch can (mtime mismatch -> full verify
// -> fallback recompile). The same-size/same-tick residual (stamp
// matches, wrong bytes trusted) is a documented non-goal in
// shared_storage.rs, not asserted here.
#[cargo_test]
fn same_size_corruption_with_bumped_mtime_falls_back() {
    Package::new("bar4", "0.1.0")
        .file(
            "src/lib.rs",
            r#"
pub fn foo4() {}

pub static DATA: [u8; 128 * 1024] = [0xAB; 128 * 1024];
"#,
        )
        .publish();

    let a = workspace_project("ws-a4", true);
    a.change_file(
        "Cargo.toml",
        r#"
                [package]
                name = "foo4"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar4 = "0.1.0"

                [profile.dev]
                trim-paths = "object"
            "#,
    );
    a.change_file("src/main.rs", "fn main() { bar4::foo4(); }");
    a.cargo("build")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .run();

    let rlib_path = a
        .glob("target/debug/build/bar4/*/out/libbar4-*.rlib")
        .map(Result::unwrap)
        .next()
        .expect("bar4 rlib exists");
    let rlib = fs::read(&rlib_path).unwrap();
    let hash = blake3::hash(&rlib).to_hex().to_string();
    let object = paths::cargo_home()
        .join("storage/v1/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert!(
        object.exists(),
        "expected CAS object at {}",
        object.display()
    );
    let object_len = fs::metadata(&object).unwrap().len();
    assert!(
        object_len > 64 * 1024,
        "fixture object must exceed SMALL_OBJECT_HASH_THRESHOLD (64 * 1024,          shared_storage.rs) for this test to isolate the mtime stamp, got {object_len} bytes"
    );
    assert_eq!(object_len, rlib.len() as u64);

    // Same-length garbage: size stamp still matches, mtime must trip it.
    let garbage = vec![0xABu8; rlib.len()];
    assert_ne!(garbage, rlib);
    fs::write(&object, &garbage).unwrap();
    assert_eq!(fs::metadata(&object).unwrap().len(), rlib.len() as u64);
    object.move_in_time(|sec, _nsec| (sec + 7200, 0));

    a.root().join("target").rm_rf();
    let mut cmd = a.cargo("build");
    let out = cmd
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .run();
    assert_eq!(out.code, Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Compiling bar4") || stderr.contains("Restoring bar4"),
        "expected fallback compilation when same-size corruption trips the stamp:\n{stderr}"
    );
    assert!(
        !stderr.contains("restored from cache"),
        "corrupt object must not restore from cache:\n{stderr}"
    );
}

#[cargo_test]
fn warning_replays_on_cas_restore() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() { let unused = 5; }")
        .publish();

    // `-vv` (extra-verbose) so the registry dependency's warnings are
    // shown (and cached)
    // instead of being cap-linted away.
    let a = workspace_project("ws-a", true);
    let mut cmd = a.cargo("build -vv");
    let out = cmd.run();
    let stderr_a = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr_a.contains("unused variable"),
        "first build:\n{stderr_a}"
    );

    let b = workspace_project("ws-b", true);
    let mut cmd = b.cargo("build -vv");
    let out = cmd.run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("(1 restored from cache)"),
        "expected restore in second workspace:\n{stderr}"
    );
    assert!(
        stderr.contains("unused variable"),
        "expected warning to replay on restore:\n{stderr}"
    );
}
