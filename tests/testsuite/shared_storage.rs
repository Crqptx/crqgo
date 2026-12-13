use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cargo_test_support::compare::assert_e2e;
use cargo_test_support::paths::ReadOnly;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, paths, prelude::*, project, str, t};
use snapbox::Redactions;

use crate::prelude::*;

#[cargo_test]
fn enabled_by_default() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    // No `-Zshared-object-storage` flag: crqgo enables shared storage by default.
    p.cargo("build").run();

    assert!(paths::home().join(".cargo/storage/v1").exists());
}

#[cargo_test]
fn disabled_with_explicit_opt_out() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .arg("-Zshared-object-storage=no")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .run();

    assert!(!paths::home().join(".cargo/storage").exists());
}

#[cargo_test]
fn readonly_cargo_home_still_works() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("generate-lockfile").run();
    p.cargo("fetch --locked").run();

    let _readonly = ReadOnly::new(paths::cargo_home());
    p.cargo("build")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .run();
}

#[cargo_test]
fn should_deduplicate_basic_rustc_artifacts() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    let verify_files_deduplicated = || {
        for extension in ["rlib", "rmeta"] {
            let artifact = p
                .glob(&format!(
                    "target/debug/build/bar/*/out/libbar-*.{extension}"
                ))
                .next()
                .unwrap()
                .unwrap();
            let contents = t!(fs::read(&artifact));
            let hash = blake3::hash(&contents).to_hex();
            let object = object(hash.as_str());
            assert!(object.is_file(), "missing object: {}", object.display());
            assert_eq!(t!(fs::read(&object)), contents);
            assert_linked(&artifact, &object);
        }
    };

    // Build and verify the files are deduplicated.
    // Then clean and reverify the files are deduplicated from the previous run.

    p.cargo("build")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .run();

    verify_files_deduplicated();

    p.cargo("clean").run();

    p.cargo("build")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .run();

    verify_files_deduplicated();
}

#[cargo_test]
fn should_save_build_manifest() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .enable_mac_dsym()
        .run();

    shared_storage().assert_dir_layout(
        str![[r#"
[ROOT]/home/.cargo/storage/v1/build-index/[HASH]
[ROOT]/home/.cargo/storage/v1/index/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]

"#]],
        &[],
    );

    // Find the build manifest through the index and verify it matches its hash
    let manifest_hash = partitioned_hash(&partitioned_file("build-index"));
    let contents = t!(fs::read_to_string(object(&manifest_hash)));
    assert_e2e().redact_with(with_hash()).eq(
        &contents,
        str![[r#"
{
  "unit_outputs": [
    "[HASH]"
  ]
}
"#]]
        .is_json(),
    );
    assert_eq!(
        manifest_hash,
        blake3::hash(contents.as_bytes()).to_hex().as_str()
    );

    // Find the unit output from the build manifest and verify it matches its hash
    let manifest: serde_json::Value = serde_json::from_str(&contents).unwrap();
    let unit_output = manifest["unit_outputs"][0].as_str().unwrap();
    assert_eq!(manifest, serde_json::json!({"unit_outputs": [unit_output]}));
    let unit_contents = t!(fs::read(object(unit_output)));
    let unit_json: serde_json::Value = serde_json::from_slice(&unit_contents).unwrap();
    let objects = unit_json["objects"].as_object().unwrap();
    assert_eq!(
        objects
            .keys()
            .map(|k| k.rsplit('.').next().unwrap())
            .collect::<Vec<_>>(),
        ["d", "rlib", "rmeta"]
    );
    let metas = unit_json["object_metas"].as_object().unwrap();
    assert_eq!(metas.len(), objects.len());
    for (rel, meta) in metas {
        assert!(objects.contains_key(rel));
        assert!(meta["size"].as_u64().is_some_and(|s| s > 0));
        assert!(meta["modified_millis"].as_u64().is_some());
    }
    let extras = unit_json["extra_metas"].as_object().unwrap();
    assert!(!extras.is_empty(), "dep-info/output-cache stamps present");
    for meta in extras.values() {
        assert!(meta["size"].as_u64().is_some_and(|s| s > 0));
    }
    assert_eq!(unit_output, blake3::hash(&unit_contents).to_hex().as_str());

    // Verify every object referenced by the unit output exists
    let unit: serde_json::Value = serde_json::from_slice(&unit_contents).unwrap();
    for hash in unit["objects"].as_object().unwrap().values() {
        assert!(object(hash.as_str().unwrap()).is_file());
    }
}

#[cargo_test]
fn stores_dependency_artifact_by_content_hash() {
    Package::new("bar", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .run();

    let artifact = p
        .glob("target/debug/build/bar/*/out/libbar-*.rlib")
        .next()
        .unwrap()
        .unwrap();
    let contents = t!(fs::read(artifact));
    let hash = blake3::hash(&contents).to_hex();
    let hash = hash.as_str();
    let object = shared_storage()
        .join("objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert_eq!(t!(fs::read(object)), contents);
}

#[cargo_test]
fn gc_preserves_artifacts_shared_with_live_manifest() {
    Package::new("bar", "0.1.0").publish();
    Package::new("baz", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
                baz = { version = "0.1.0", optional = true }
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    let storage_files = || {
        shared_storage()
            .ls_r()
            .into_iter()
            .filter(|path| path.is_file())
            .collect::<Vec<_>>()
    };

    p.cargo("build")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .enable_mac_dsym()
        .run();

    let live_files = storage_files();
    let live_usage = partitioned_file("build-index");

    // Both manifests reference bar, but only this manifest references baz.
    p.cargo("build --features baz")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .enable_mac_dsym()
        .run();

    shared_storage().assert_dir_layout(
        str![[r#"
[ROOT]/home/.cargo/storage/v1/build-index/[HASH]
[ROOT]/home/.cargo/storage/v1/build-index/[HASH]
[ROOT]/home/.cargo/storage/v1/index/[HASH]
[ROOT]/home/.cargo/storage/v1/index/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]

"#]],
        &[],
    );

    // Set the time of the usage to be in the past for the manifest that references baz
    for usage in shared_storage().join("build-index").ls_r() {
        if usage.is_file() && usage != live_usage {
            t!(fs::write(usage, "0"));
        }
    }

    // CAS index entries are also GC roots, so age the index entry for the
    // unit whose outputs mention `baz` as well.
    for entry in shared_storage().join("index").ls_r() {
        if !entry.is_file() {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&entry) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(contents.as_bytes()) else {
            continue;
        };
        let Some(unit_output) = value["unit_output"].as_str() else {
            continue;
        };
        let Ok(unit_contents) = fs::read_to_string(object(unit_output)) else {
            continue;
        };
        if unit_contents.contains("libbaz") {
            entry.move_in_time(|_, _| (-30 * 24 * 3600, 0));
        }
    }

    p.cargo("clean gc --max-shared-storage-age=1day")
        .args(&["-Zgc", "-Zshared-object-storage"])
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .run();

    shared_storage().assert_dir_layout(
        str![[r#"
[ROOT]/home/.cargo/storage/v1/build-index/[HASH]
[ROOT]/home/.cargo/storage/v1/index/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]
[ROOT]/home/.cargo/storage/v1/objects/[HASH]

"#]],
        &[],
    );
    assert_eq!(storage_files(), live_files);
}

#[cargo_test]
fn should_not_rebuild_when_output_mtimes_are_older_than_dependencies() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-env-changed=FOO") }"#,
        )
        .publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/main.rs", "extern crate bar; fn main() { bar::foo(); }")
        .build();

    let check = |foo: &str, stderr_data: Option<snapbox::data::Inline>| {
        let mut exec = p.cargo("check -v");
        exec.env("FOO", foo)
            .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
            .arg("-Zshared-object-storage")
            .masquerade_as_nightly_cargo(&["shared-object-storage"]);

        if let Some(stderr_data) = stderr_data {
            exec.with_stderr_data(stderr_data);
        }

        exec.run();
    };

    // Check causing the artifacts to be linked into object storage
    check("1", None);

    let past = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 3600;
    p.root().move_in_time(|_, _| (past, 0));
    p.build_dir().move_in_time(|_, _| (past, 0));

    // Check again and verify that we are fresh
    check(
        "1",
        Some(str![[r#"
[FRESH] bar v0.1.0
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]]),
    );

    // Check again, this time changing FOO which will cause an expected rebuild
    check("2", None);

    // Verify that we are fresh, even when outputs deduplicated from object storage
    check(
        "2",
        Some(str![[r#"
[FRESH] bar v0.1.0
[FRESH] foo v0.1.0 ([ROOT]/foo)
[CUTOFF] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s (1 cut off)

"#]]),
    );
}

#[cargo_test]
fn skips_shared_storage_on_different_filesystems() {
    Package::new("bar", "0.1.0").publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .arg("-Zshared-object-storage")
        .env("__CARGO_TEST_SHARED_STORAGE_DIFFERENT_FILESYSTEM", "1")
        .masquerade_as_nightly_cargo(&["shared-object-storage"])
        .with_stderr_data(str![[r#"
[UPDATING] `dummy-registry` index
[LOCKING] 1 package to highest compatible version
[DOWNLOADING] crates ...
[DOWNLOADED] bar v0.1.0 (registry `dummy-registry`)
[WARNING] shared object storage is disabled because CARGO_HOME and the build directory are on different filesystems; build artifacts will not be deduplicated (object storage and build-dir are on different file systems)
[COMPILING] bar v0.1.0
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[WARNING] unused dependency `bar`
 --> Cargo.toml:8:17
  |
8 |                 bar = "0.1.0"
  |                 ^^^
  |
  = [NOTE] `cargo::unused_dependencies` is set to `warn` by default
[HELP] consider removing the dependency on `bar`
[WARNING] `foo` (manifest) generated 1 warning
[FINISHED] `dev` profile [unoptimized + partial debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    assert!(
        shared_storage().read_dir().unwrap().next().is_none(),
        "expected empty shared storage"
    );
}

#[cargo_test]
fn should_not_deduplicate_build_script_outputs() {
    Package::new("bar", "0.1.0")
        .file(
            "build.rs",
            r#"
                use std::io::Write;

                fn main() {
                    println!("cargo::rerun-if-env-changed=BUILD_SCRIPT_OUTPUT");
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(out.join("generated.txt"))
                        .unwrap();
                    writeln!(file, "{}", std::env::var("BUILD_SCRIPT_OUTPUT").unwrap()).unwrap();
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"pub const GENERATED: &str = include_str!(concat!(env!("OUT_DIR"), "/generated.txt"));"#,
        )
        .publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    // OUT_DIR is not wiped before reruns so build scripts can mutate previously written files.
    for (value, expected) in [("first", "first\n"), ("second", "first\nsecond\n")] {
        p.cargo("build")
            .env("BUILD_SCRIPT_OUTPUT", value)
            .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
            .arg("-Zshared-object-storage")
            .masquerade_as_nightly_cargo(&["shared-object-storage"])
            .run();

        let output = p
            .glob("target/debug/build/bar/*/out/generated.txt")
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), expected);
        let hash = blake3::hash(expected.as_bytes()).to_hex();
        assert!(!object(hash.as_str()).exists());

        // Compiled artifacts are still eligible for object storage.
        let artifact = p
            .glob("target/debug/build/bar/*/out/libbar-*.rlib")
            .next()
            .unwrap()
            .unwrap();
        let contents = t!(fs::read(&artifact));
        let hash = blake3::hash(&contents).to_hex();
        assert_linked(&artifact, object(hash.as_str()));
    }
}

/// Ages every build-index usage entry to epoch 0 and every CAS index
/// entry's mtime 30 days into the past, so a subsequent
/// `clean gc --max-shared-storage-age=1day` evicts anything not protected
/// by a live (fresh) manifest/index.
fn age_all_usage() {
    let index = shared_storage().join("build-index");
    if index.exists() {
        for entry in index.ls_r() {
            if entry.is_file() {
                t!(fs::write(&entry, "0"));
            }
        }
    }
    let cas_index = shared_storage().join("index");
    if cas_index.exists() {
        for entry in cas_index.ls_r() {
            if entry.is_file() {
                entry.move_in_time(|_, _| (-30 * 24 * 3600, 0));
            }
        }
    }
}

fn shared_storage_gc(p: &Project) {
    p.cargo("clean gc --max-shared-storage-age=1day")
        .args(&["-Zgc", "-Zshared-object-storage"])
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .run();
}

/// Layout for the replay-skip tests: `foo` (local lib) -> `lib_a`
/// (registry, non-local, deduped, cutoff-eligible) -> `lib_b` (patched
/// to a path crate inside the project so the test can make a
/// private-only edit to it). A private edit rebuilds `lib_b` with an
/// unchanged public API, so `lib_a`'s fingerprint is stale-dep-only
/// with a matching API hash and its gate replays — while `lib_a`,
/// being a registry package, goes through the dedup step whose
/// replay-skip is under test. (An all-path chain never reaches dedup:
/// local units are excluded by `should_dedup_out_dir`; an all-registry
/// chain cannot be privately edited, and a version bump changes the
/// dep's package identity, which `cutoff_local_eligible` rejects.)
fn cutoff_project() -> Project {
    Package::new("lib_a", "0.1.0")
        .file(
            "src/lib.rs",
            "pub fn a_fn() -> u64 { lib_b::public_fn() as u64 }",
        )
        .dep("lib_b", "0.1.0")
        .publish();

    project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            lib_a = "0.1.0"

            [patch.crates-io]
            lib_b = { path = "lib_b" }
            "#,
        )
        .file("src/lib.rs", "pub fn use_it() -> u64 { lib_a::a_fn() }")
        .file(
            "lib_b/Cargo.toml",
            r#"
            [package]
            name = "lib_b"
            version = "0.1.0"
            edition = "2015"
            "#,
        )
        .file(
            "lib_b/src/lib.rs",
            "pub fn public_fn() -> u32 {\n    private_helper()\n}\n\nfn private_helper() -> u32 {\n    1\n}\n",
        )
        .build()
}

fn shared_storage_build_verbose(p: &Project) -> String {
    let mut cmd = p.cargo("build -v");
    cmd.env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
        .arg("-Zshared-object-storage")
        .masquerade_as_nightly_cargo(&["shared-object-storage"]);
    let out = cmd.run();
    assert_eq!(out.code, Some(0));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Reads the recorded unit-output hash for `crate` from its fingerprint
/// `output-hash` file. Returns `None` until the first deduped build.
fn recorded_hash_for(p: &Project, krate: &str) -> Option<String> {
    let files: Vec<_> = p
        .glob(&format!(
            "target/debug/build/{krate}/*/fingerprint/output-hash"
        ))
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        files.len(),
        1,
        "expected exactly one {krate} output-hash file, got {files:?}"
    );
    let contents = fs::read_to_string(&files[0]).unwrap();
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// First-build helper for the replay tests: builds the path chain, then
/// builds again after patching to the registry so `lib_a` is deduped as
/// a non-local unit. Returns the recorded `lib_a` unit-output hash.
fn deduped_lib_a_hash(p: &Project) -> String {
    let stderr = shared_storage_build_verbose(p);
    let recorded = recorded_hash_for(p, "lib_a");
    assert!(
        recorded.is_some(),
        "lib_a must be deduped as a registry unit after the patch build:\n{stderr}\n\
         fingerprint layout: {:?}",
        p.glob("target/debug/build/lib_a/*/fingerprint/*")
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    );
    recorded.unwrap()
}

/// Early-cutoff replay-skip: `lib_a` is a gate unit whose dep is stale
/// but API-unchanged, so it replays (no rustc run). The dedup
/// post-finish step must skip re-hashing, restore its `output-hash`
/// file, and register the previously recorded unit output in the build
/// manifest so GC keeps its objects alive.
#[cargo_test]
fn early_cutoff_replay_registers_recorded_hash_in_manifest() {
    let p = cutoff_project();
    let recorded = deduped_lib_a_hash(&p);
    let members = assert_unit_output_complete(&recorded);
    assert!(
        !members.is_empty(),
        "lib_a unit output must have member objects"
    );

    // Only a fresh manifest from the replay build protects lib_a's
    // objects during GC (all older usage entries aged out below).
    age_all_usage();

    // Private-only edit to lib_b: lib_b recompiles, lib_a's gate replays.
    p.change_file(
        "lib_b/src/lib.rs",
        "pub fn public_fn() -> u32 {\n    private_helper()\n}\n\nfn private_helper() -> u32 {\n    2\n}\n",
    );

    let stderr = shared_storage_build_verbose(&p);
    assert!(
        !stderr.contains("--crate-name lib_a"),
        "lib_a must replay via early cutoff, not recompile:\n{stderr}"
    );
    assert!(
        stderr.contains("--crate-name lib_b"),
        "lib_b must have recompiled:\n{stderr}"
    );

    // The output-hash file was restored and names the same complete
    // unit output (a fresh full dedup of identical outputs would also
    // produce the same hash, so the GC assertion below is what pins
    // manifest registration; existence of the file pins the restore).
    let after =
        recorded_hash_for(&p, "lib_a").expect("lib_a output-hash must be restored after replay");
    assert_eq!(after, recorded, "replay must keep the recorded unit output");
    let manifests = all_manifest_unit_outputs();
    assert!(
        manifests.iter().any(|m| m.contains(&recorded)),
        "expected a manifest referencing {recorded}, got {manifests:?}"
    );

    shared_storage_gc(&p);
    for hash in &members {
        assert!(
            object(hash).is_file(),
            "member object {hash} must survive GC (manifest-protected)"
        );
    }
    assert!(object(&recorded).is_file(), "top object must survive GC");
}

/// Replay-skip fallthrough: when a member object of the recorded unit
/// output was evicted before the replay, the completeness check must
/// fail and the full dedup path must run — re-linking the missing
/// objects and registering a complete entry — so the build still
/// succeeds with correct outputs and a valid manifest (no dangling
/// pointer). The top object still exists, so only the member-level
/// completeness check can catch this.
#[cargo_test]
fn early_cutoff_replay_falls_through_when_member_evicted() {
    let p = cutoff_project();
    let recorded = deduped_lib_a_hash(&p);
    let members = assert_unit_output_complete(&recorded);
    assert!(!members.is_empty(), "lib_a must have member objects");

    let victim = members[0].clone();
    fs::remove_file(object(&victim)).unwrap();
    assert!(
        object(&recorded).exists(),
        "top object still exists — only the completeness check can catch this"
    );

    p.change_file(
        "lib_b/src/lib.rs",
        "pub fn public_fn() -> u32 {\n    private_helper()\n}\n\nfn private_helper() -> u32 {\n    2\n}\n",
    );
    let stderr = shared_storage_build_verbose(&p);
    assert!(
        !stderr.contains("--crate-name lib_a"),
        "lib_a gate must still replay (fallthrough is dedup, not recompile):\n{stderr}"
    );

    // Full dedup re-hashed the (replayed) outputs. The replayed files
    // carry lib_b's new metadata hash, so the fallthrough entry is a
    // new hash whose members are re-linked from the current out-dir —
    // the evicted member's *old* content hash need not reappear. What
    // must hold: the current output-hash names a complete entry
    // (every member present), that entry is manifest-referenced, and
    // the build did not register the incomplete recorded entry (which
    // a bare-existence skip would have done, leaving a dangling
    // pointer — the recorded entry's victim member is still missing).
    assert!(
        !object(&victim).exists(),
        "victim member stays evicted (old entry superseded, not repaired in place)"
    );
    let after = recorded_hash_for(&p, "lib_a").expect("lib_a output-hash must exist");
    let _ = assert_unit_output_complete(&after);
    let manifests = all_manifest_unit_outputs();
    assert!(
        manifests.iter().any(|m| m.contains(&after)),
        "expected a manifest referencing {after}, got {manifests:?}"
    );
}

/// Asserts every object referenced by `unit_output` exists, and returns
/// the member hashes.
fn assert_unit_output_complete(unit_output: &str) -> Vec<String> {
    let top = object(unit_output);
    assert!(
        top.is_file(),
        "missing unit-output object: {}",
        top.display()
    );
    let unit: serde_json::Value = serde_json::from_slice(&fs::read(&top).unwrap()).unwrap();
    let members: Vec<String> = unit["objects"]
        .as_object()
        .unwrap()
        .values()
        .map(|h| h.as_str().unwrap().to_string())
        .collect();
    for hash in &members {
        assert!(
            object(hash).is_file(),
            "missing member object {hash} for unit output {unit_output}"
        );
    }
    members
}

/// Reads the manifests (build-index entries) as sets of unit-output
/// hashes. The newest manifest written by a build is the one whose
/// usage timestamp is largest; tests compare the full set of manifests
/// written so far instead of guessing which is newest.
fn all_manifest_unit_outputs() -> Vec<std::collections::BTreeSet<String>> {
    let mut out = Vec::new();
    let index = shared_storage().join("build-index");
    if !index.exists() {
        return out;
    }
    for entry in index.ls_r() {
        if !entry.is_file() {
            continue;
        }
        let hash = partitioned_hash(&entry);
        let contents = fs::read_to_string(object(&hash)).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&contents).unwrap();
        let hashes: std::collections::BTreeSet<String> = manifest["unit_outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap().to_string())
            .collect();
        out.push(hashes);
    }
    out
}

fn shared_storage() -> PathBuf {
    paths::home().join(".cargo/storage/v1")
}

fn object(hash: &str) -> PathBuf {
    shared_storage()
        .join("objects")
        .join(&hash[..2])
        .join(&hash[2..])
}

/// Returns the first file in a shared storage dir partitioned by `hash[..2]/hash[2..]`.
fn partitioned_file(dir: &str) -> PathBuf {
    let pattern = shared_storage().join(dir).join("*").join("*");
    glob::glob(&pattern.to_string_lossy())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
}

/// Rebuilds the hash from a path partitioned by `hash[..2]/hash[2..]`.
fn partitioned_hash(path: &Path) -> String {
    let prefix = path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let suffix = path.file_name().unwrap().to_str().unwrap();
    format!("{prefix}{suffix}")
}

#[track_caller]
fn assert_linked(a: impl AsRef<Path>, b: impl AsRef<Path>) {
    let a = a.as_ref();
    let b = b.as_ref();
    assert!(
        same_file::is_same_file(a, b).expect("failed to compare file identities"),
        "{} and {} are not hardlinked",
        a.display(),
        b.display()
    );
}

fn with_hash() -> Redactions {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex = RE.get_or_init(|| regex::Regex::new(r"(?<redacted>[0-9a-f]{64})").unwrap());

    let mut redactions = assert_e2e().redactions().clone();
    redactions.insert("[HASH]", regex).unwrap();

    redactions
}
