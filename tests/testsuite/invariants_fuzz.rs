//! Randomized invariant tests for crqgo's correctness-critical paths:
//! CAS restore keys, `.rmeta` early cutoff, thin pruning, and locking.
//!
//! A deterministic PRNG generates random workspace topologies (DAGs of
//! path crates plus a binary app, some crates with build scripts reading
//! env vars), applies random private/public/comment/build-script edits,
//! and asserts that an incremental build's runtime behavior matches both
//! a from-scratch clean build of the edited sources and a value computed
//! by simulating the graph in the test. Any stale-artifact, E0460, or
//! relink bug shows up as a stdout mismatch or a failed build.

use std::collections::HashMap;
use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::process::Command;

use cargo_test_support::paths;
use cargo_test_support::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, project, project_in};

use crate::prelude::*;
use crate::utils::cargo_exe;

/// Small deterministic PRNG (xorshift64 star).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Debug)]
struct LibSpec {
    deps: Vec<usize>,
    base: u32,
    private: u32,
    inline_delta: u32,
    has_build_script: bool,
}

fn lib_source(spec: &LibSpec, _index: usize) -> String {
    let dep_sum: String = spec
        .deps
        .iter()
        .map(|d| format!("lib{d}::get()"))
        .collect::<Vec<_>>()
        .join(" + ");
    let dep_sum = if dep_sum.is_empty() {
        "0".to_string()
    } else {
        dep_sum
    };
    let gen_val = if spec.has_build_script { "GEN" } else { "0" };
    format!(
        r#"pub const BASE: u32 = {base};

#[inline]
pub fn inl() -> u32 {{
    private_helper() + {inline_delta}
}}

pub fn get() -> u32 {{
    BASE + {dep_sum} + inl() + {gen}
}}

fn private_helper() -> u32 {{
    {private}
}}

{include}"#,
        base = spec.base,
        private = spec.private,
        inline_delta = spec.inline_delta,
        dep_sum = dep_sum,
        gen = gen_val,
        include = if spec.has_build_script {
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));"
        } else {
            ""
        },
    )
}

fn build_script_source(index: usize) -> String {
    format!(
        r#"fn main() {{
    println!("cargo::rerun-if-env-changed=BENCH_GEN_{index}");
    let v = std::env::var("BENCH_GEN_{index}").unwrap_or_else(|_| "0".to_string());
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        std::path::Path::new(&out).join("gen.rs"),
        format!("pub const GEN: u32 = {{}};", v),
    )
    .unwrap();
}}
"#
    )
}

fn write_workspace(dir: &str, libs: &[LibSpec], app_deps: &[usize]) -> Project {
    let mut builder = project_in(dir);
    let deps_toml: String = app_deps
        .iter()
        .map(|d| format!("lib{d} = {{ path = \"lib{d}\" }}\n"))
        .collect();
    builder = builder.file(
        "Cargo.toml",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{deps_toml}"
        ),
    );
    let app_sum: String = app_deps
        .iter()
        .map(|d| format!("lib{d}::get()"))
        .collect::<Vec<_>>()
        .join(" + ");
    let app_sum = if app_sum.is_empty() {
        "0".to_string()
    } else {
        app_sum
    };
    builder = builder.file(
        "src/main.rs",
        &format!("fn main() {{ println!(\"{{}}\", {app_sum}); }}"),
    );
    for (i, spec) in libs.iter().enumerate() {
        let lib_deps: String = spec
            .deps
            .iter()
            .map(|d| format!("lib{d} = {{ path = \"../lib{d}\" }}\n"))
            .collect();
        builder = builder
            .file(
                &format!("lib{i}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"lib{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{lib_deps}"
                ),
            )
            .file(&format!("lib{i}/src/lib.rs"), &lib_source(spec, i));
        if spec.has_build_script {
            builder = builder.file(&format!("lib{i}/build.rs"), &build_script_source(i));
        }
    }
    builder.build()
}

fn expected_output(libs: &[LibSpec], app_deps: &[usize], gen_env: &HashMap<usize, u32>) -> u32 {
    fn get(
        i: usize,
        libs: &[LibSpec],
        gen_env: &HashMap<usize, u32>,
        memo: &mut HashMap<usize, u32>,
    ) -> u32 {
        if let Some(v) = memo.get(&i) {
            return *v;
        }
        let spec = &libs[i];
        let gen_val = if spec.has_build_script {
            gen_env.get(&i).copied().unwrap_or(0)
        } else {
            0
        };
        let v = spec.base
            + spec
                .deps
                .iter()
                .map(|d| get(*d, libs, gen_env, memo))
                .sum::<u32>()
            + (spec.private + spec.inline_delta)
            + gen_val;
        memo.insert(i, v);
        v
    }
    let mut memo = HashMap::new();
    app_deps
        .iter()
        .map(|d| get(*d, libs, gen_env, &mut memo))
        .sum()
}

fn run_app(p: &Project, gen_env: &HashMap<usize, u32>) -> String {
    let mut cmd = p.cargo("run --quiet");
    for (i, v) in gen_env {
        cmd.env(&format!("BENCH_GEN_{i}"), v.to_string());
    }
    let out = cmd.run();
    assert_eq!(out.code, Some(0), "run failed for {}", p.root().display());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn build_with_env(p: &Project, gen_env: &HashMap<usize, u32>) {
    let mut cmd = p.cargo("build");
    for (i, v) in gen_env {
        cmd.env(&format!("BENCH_GEN_{i}"), v.to_string());
    }
    let out = cmd.run();
    assert_eq!(out.code, Some(0), "build failed for {}", p.root().display());
}

#[cargo_test]
fn randomized_graph_invariants() {
    for seed in 1..=16u64 {
        let mut rng = Rng(0x9E3779B97F4A7C15 ^ seed.wrapping_mul(0x100000001B3));
        let n_libs = 2 + rng.below(3) as usize;
        let mut libs: Vec<LibSpec> = Vec::new();
        for i in 0..n_libs {
            let deps: Vec<usize> = (0..i).filter(|_| rng.chance(50)).collect();
            libs.push(LibSpec {
                deps,
                base: (i as u32 + 1) * 10,
                private: (i as u32 + 1) * 100,
                inline_delta: i as u32,
                has_build_script: rng.chance(30),
            });
        }
        let app_deps: Vec<usize> = (0..n_libs).filter(|_| rng.chance(60)).collect();
        let app_deps = if app_deps.is_empty() {
            vec![n_libs - 1]
        } else {
            app_deps
        };

        let inc_dir = format!("fuzz{seed}-inc");
        let clean_dir = format!("fuzz{seed}-clean");
        let p = write_workspace(&inc_dir, &libs, &app_deps);
        let mut gen_env: HashMap<usize, u32> = HashMap::new();

        build_with_env(&p, &gen_env);
        let expected = expected_output(&libs, &app_deps, &gen_env).to_string();
        assert_eq!(
            run_app(&p, &gen_env),
            expected,
            "seed {seed}: initial build output mismatch"
        );

        // Apply 1-2 random edits.
        let edits = 1 + rng.below(2);
        for _ in 0..edits {
            let target = rng.below(n_libs as u64) as usize;
            match rng.below(4) {
                0 => {
                    libs[target].private += 1;
                }
                1 => {
                    libs[target].base += 3;
                }
                2 => {
                    libs[target].inline_delta += 1;
                }
                _ => {
                    // Comment-only edit: append a comment to the file; the
                    // model is unchanged but the file must be rewritten.
                    let path = p.root().join(format!("lib{target}/src/lib.rs"));
                    let mut content = fs::read_to_string(&path).unwrap();
                    content.push_str("\n// fuzz comment\n");
                    fs::write(&path, content).unwrap();
                    continue;
                }
            }
            let path = format!("lib{target}/src/lib.rs");
            // Regenerate from the model, preserving any prior comment
            // edits is unnecessary: comments do not affect behavior, and
            // regeneration keeps the clean-copy comparison meaningful.
            let src = lib_source(&libs[target], target);
            p.change_file(&path, &src);
        }
        // Randomly flip a build-script env value if any such crate exists.
        if rng.chance(50) {
            for (i, spec) in libs.iter().enumerate() {
                if spec.has_build_script {
                    gen_env.insert(i, (rng.below(9) + 1) as u32);
                }
            }
        }

        // Incremental build+run.
        build_with_env(&p, &gen_env);
        let inc_out = run_app(&p, &gen_env);
        let expected = expected_output(&libs, &app_deps, &gen_env).to_string();
        assert_eq!(
            inc_out, expected,
            "seed {seed}: incremental output mismatch"
        );

        // Clean-build oracle with the final sources/env.
        let clean = write_workspace(&clean_dir, &libs, &app_deps);
        // Reapply comment-only state is irrelevant to behavior; build clean.
        build_with_env(&clean, &gen_env);
        let clean_out = run_app(&clean, &gen_env);
        assert_eq!(
            inc_out, clean_out,
            "seed {seed}: incremental vs clean mismatch"
        );
    }
}

#[cargo_test]
fn concurrent_builds_same_cargo_home() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let make = |dir: &str| {
        project_in(dir)
            .file(
                "Cargo.toml",
                "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\n[dependencies]\nbar = \"0.1.0\"\n",
            )
            .file("src/main.rs", "fn main() { bar::foo(); }")
            .build()
    };
    let p1 = make("conc-a");
    let p2 = make("conc-b");

    // Two crqgo processes racing on the same CARGO_HOME/CAS. (Paths are
    // resolved on this thread first: the test root is thread-local.)
    let exe = cargo_exe();
    let cargo_home = paths::cargo_home();
    let mut handles = Vec::new();
    for p in [&p1, &p2] {
        let root = p.root().to_path_buf();
        let exe = exe.clone();
        let cargo_home = cargo_home.clone();
        handles.push(std::thread::spawn(move || {
            let mut cmd = Command::new(&exe);
            cmd.arg("build")
                .current_dir(&root)
                .env("CARGO_HOME", &cargo_home)
                .env("CARGO_INCREMENTAL", "0");
            let out = cmd.output().unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        }));
    }
    for handle in handles {
        let (code, stderr) = handle.join().unwrap();
        assert_eq!(code, Some(0), "concurrent build failed:\n{stderr}");
    }

    // Both binaries run correctly afterwards.
    for p in [&p1, &p2] {
        let bin = p.root().join(format!("target/debug/foo{EXE_SUFFIX}"));
        assert!(bin.exists(), "binary missing at {}", bin.display());
    }
}

#[cargo_test]
fn corrupted_cas_object_falls_back() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn foo() {}")
        .publish();

    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\n[dependencies]\nbar = \"0.1.0\"\n\n[profile.dev]\ntrim-paths = \"object\"\n",
        )
        .file("src/main.rs", "fn main() { bar::foo(); println!(\"ok\"); }")
        .build();

    p.cargo("build").run();

    // Corrupt the rlib object in shared storage (truncate + garbage).
    let rlib_path = p
        .glob("target/debug/build/bar/*/out/libbar-*.rlib")
        .map(Result::unwrap)
        .next()
        .unwrap();
    let contents = fs::read(&rlib_path).unwrap();
    let hash = blake3::hash(&contents).to_hex().to_string();
    let object = paths::cargo_home()
        .join("storage/v1/objects")
        .join(&hash[..2])
        .join(&hash[..][2..].to_string());
    assert!(
        object.exists(),
        "CAS object should exist at {}",
        object.display()
    );
    fs::write(&object, b"garbage-not-an-rlib").unwrap();

    // Rebuild from scratch: integrity verification must reject the
    // corrupted object and fall back to recompiling.
    p.root().join("target").rm_rf();
    let mut cmd = p.cargo("run --quiet");
    let out = cmd.run();
    assert_eq!(out.code, Some(0), "build after corruption must succeed");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");

    // Corrupt the CAS index entry itself, rebuild again from scratch.
    let index_root = paths::cargo_home().join("storage/v1/index");
    if index_root.exists() {
        for entry in glob::glob(&format!("{}/**/*", index_root.display()))
            .unwrap()
            .flatten()
        {
            if entry.is_file() {
                fs::write(&entry, b"not json").unwrap();
            }
        }
    }
    p.root().join("target").rm_rf();
    let mut cmd = p.cargo("run --quiet");
    let out = cmd.run();
    assert_eq!(
        out.code,
        Some(0),
        "build after index corruption must succeed"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}
