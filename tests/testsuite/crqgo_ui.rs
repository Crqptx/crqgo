//! Tests for the branded `crqgo` CLI UX: argv0/`CRQGO_UI`-keyed help and
//! version rendering, the `Restoring`/`Cutoff` status verbs, the rich
//! `Finished` receipt, and the `crqgo cache` subcommand.

use std::fs;
use std::path::Path;
use std::process::Command;

use cargo_test_support::registry::Package;
use cargo_test_support::{Project, paths, prelude::*, project, project_in};

use crate::prelude::*;
use crate::utils::{cargo_exe, cargo_process};

const TAGLINE: &str =
    "crqgo — High-speed, zero-bloat Rust build engine (CAS cache, early cutoff, ephemeral builds)";

fn run_output(bin: &Path, args: &[&str], cwd: &Path) -> (String, String) {
    let out = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .env("CARGO_HOME", paths::cargo_home())
        .env_remove("CRQGO_UI")
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected success for {args:?}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cargo_test]
fn branded_help_and_version_via_renamed_binary() {
    let dir = tempfile::tempdir().unwrap();
    let crqgo = dir
        .path()
        .join("crqgo")
        .with_extension(std::env::consts::EXE_EXTENSION);
    fs::copy(cargo_exe(), &crqgo).unwrap();

    let (stdout, _) = run_output(&crqgo, &["--help"], dir.path());
    assert!(
        stdout.contains(TAGLINE),
        "expected branded tagline:\n{stdout}"
    );
    assert!(
        stdout.contains("Usage: crqgo"),
        "expected crqgo usage:\n{stdout}"
    );
    assert!(
        stdout.contains("cache       Inspect and garbage-collect the shared CAS cache"),
        "expected cache command in help:\n{stdout}"
    );
    assert!(
        !stdout.contains("Rust's package manager"),
        "branded help must not use the legacy tagline:\n{stdout}"
    );

    let (stdout, _) = run_output(&crqgo, &["--version"], dir.path());
    assert!(
        stdout.contains("(crqgo by Crqptx)"),
        "expected crqgo version description:\n{stdout}"
    );

    let (stdout, _) = run_output(&crqgo, &["-vV"], dir.path());
    assert!(
        stdout.contains("fork: crqgo by Crqptx"),
        "expected verbose fork line:\n{stdout}"
    );

    // Invoked as `cargo`, rendering stays byte-identical to upstream.
    let (stdout, _) = run_output(&cargo_exe(), &["--help"], dir.path());
    assert!(
        stdout.contains("Rust's package manager"),
        "legacy help expected:\n{stdout}"
    );
    assert!(stdout.contains("Usage: cargo"), "legacy usage:\n{stdout}");
    assert!(
        !stdout.contains(TAGLINE),
        "legacy help must be unbranded:\n{stdout}"
    );

    let (stdout, _) = run_output(&cargo_exe(), &["-vV"], dir.path());
    assert!(
        !stdout.contains("fork: crqgo"),
        "legacy -vV must not print the fork line:\n{stdout}"
    );
}

#[cargo_test]
fn branded_help_via_env_override() {
    let out = cargo_process("--help").env("CRQGO_UI", "1").run();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(TAGLINE), "env-branded tagline:\n{stdout}");
    assert!(
        stdout.contains("Usage: crqgo"),
        "env-branded usage:\n{stdout}"
    );

    let out = cargo_process("--help").env("CRQGO_UI", "0").run();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Rust's package manager"),
        "CRQGO_UI=0 must stay legacy:\n{stdout}"
    );
}

/// Two workspaces sharing a CARGO_HOME, with `trim-paths = "object"` so
/// the CAS key matches across workspaces (mirrors `cas_restore.rs`).
fn cas_workspace(dir: &str) -> Project {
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
}

#[cargo_test]
fn restoring_verb_and_finished_summary_on_cas_restore() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let a = cas_workspace("ws-a");
    a.cargo("build").run();

    let b = cas_workspace("ws-b");
    let out = b.cargo("build").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Restoring bar"),
        "expected Restoring verb for the CAS-restored dependency:\n{stderr}"
    );
    assert!(
        stderr.contains("(1 restored from cache)"),
        "expected rich Finished summary:\n{stderr}"
    );
}

/// Three-crate lib chain `app -> lib_a -> lib_b` (mirrors
/// `early_cutoff.rs`): a private-only edit in `lib_b` cuts off both
/// downstream units.
fn chain_project() -> Project {
    project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            lib_a = { path = "lib_a" }
            "#,
        )
        .file("src/lib.rs", "pub fn app_fn() -> u64 { lib_a::a_fn() }")
        .file(
            "lib_a/Cargo.toml",
            r#"
            [package]
            name = "lib_a"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            lib_b = { path = "../lib_b" }
            "#,
        )
        .file(
            "lib_a/src/lib.rs",
            "pub fn a_fn() -> u64 { lib_b::public_fn() as u64 }",
        )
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
            r#"
            pub fn public_fn() -> u32 {
                private_helper()
            }

            fn private_helper() -> u32 {
                1
            }
            "#,
        )
        .build()
}

fn private_lib_b(digit: char) -> String {
    format!(
        r#"
            pub fn public_fn() -> u32 {{
                private_helper()
            }}

            fn private_helper() -> u32 {{
                {digit}
            }}
            "#
    )
}

#[cargo_test]
fn cutoff_verb_verbose_only_and_finished_summary() {
    let p = chain_project();
    p.cargo("build").run();

    p.change_file("lib_b/src/lib.rs", &private_lib_b('2'));
    let out = p.cargo("build -v").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Cutoff lib_a"),
        "expected verbose Cutoff verb for lib_a:\n{stderr}"
    );
    assert!(
        stderr.contains("Cutoff app"),
        "expected verbose Cutoff verb for app:\n{stderr}"
    );
    assert!(
        stderr.contains("(2 cut off)"),
        "expected cut-off count in Finished summary:\n{stderr}"
    );

    // Without `-v` the Cutoff verbs are suppressed, but the Finished
    // receipt still reports the count.
    p.change_file("lib_b/src/lib.rs", &private_lib_b('3'));
    let out = p.cargo("build").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Cutoff"),
        "Cutoff verbs are verbose-only:\n{stderr}"
    );
    assert!(
        stderr.contains("(2 cut off)"),
        "expected cut-off count in non-verbose Finished summary:\n{stderr}"
    );
}

#[cargo_test]
fn ephemeral_receipt_always_and_notice_verbose_only() {
    let p = project().file("src/main.rs", "fn main() {}").build();

    let out = p.cargo("build -v --ephemeral").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Ephemeral build directory:"),
        "expected verbose ephemeral notice:\n{stderr}"
    );
    assert!(
        stderr.contains("(deleted on exit)"),
        "expected ephemeral notice suffix:\n{stderr}"
    );
    assert!(
        stderr.contains(", ephemeral)"),
        "expected ephemeral footprint in Finished summary:\n{stderr}"
    );
    assert!(
        stderr.contains("target "),
        "expected target size in Finished summary:\n{stderr}"
    );

    let out = p.cargo("build --ephemeral").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Ephemeral build directory:"),
        "ephemeral notice is verbose-only:\n{stderr}"
    );
    assert!(
        stderr.contains(" (ephemeral)"),
        "ephemeral receipt is reported without -v too (size walk is verbose-only):\n{stderr}"
    );
}

#[cargo_test]
fn json_and_quiet_modes_unaffected() {
    let p = project().file("src/main.rs", "fn main() {}").build();

    let out = p.cargo("build --message-format=json").run();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"reason\":\"compiler-artifact\""),
        "expected JSON artifact messages:\n{stdout}"
    );
    assert!(
        stdout.contains("\"reason\":\"build-finished\""),
        "expected JSON build-finished message:\n{stdout}"
    );
    assert!(
        !stdout.contains("Finished `"),
        "human Finished line must stay off stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("Restoring"),
        "status verbs must stay off stdout:\n{stdout}"
    );

    // Rebuild verbosely-changed source quietly: no status chatter at all.
    p.change_file("src/main.rs", "fn main() { println!(\"hi\"); }");
    let out = p.cargo("build -q").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Compiling") && !stderr.contains("Finished"),
        "quiet mode must suppress status lines:\n{stderr}"
    );
}

#[cargo_test]
fn cache_status_and_gc() {
    let p = project().file("src/lib.rs", "pub fn foo() {}").build();
    p.cargo("build").run();

    let out = p.cargo("cache").env("CRQGO_UI", "1").run();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "Shared object storage",
        "Objects:",
        "Index entries:",
        "Build manifests:",
        "Workspace target/",
        "Size:",
        "Stale units:",
        "Engine (crqgo defaults)",
        "CAS restore:",
        "Ephemeral:",
        "Thin pruning:",
        "Run `crqgo cache gc`",
    ] {
        assert!(
            stdout.contains(needle),
            "cache status missing `{needle}`:\n{stdout}"
        );
    }
    let out = p.cargo("cache gc --dry-run").run();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Summary"),
        "expected gc dry-run summary:\n{combined}"
    );

    let out = p.cargo("cache gc").run();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Removed"),
        "expected gc summary:\n{combined}"
    );
}
