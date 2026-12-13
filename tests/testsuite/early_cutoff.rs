//! Tests for `.rmeta` early cutoff: a private-only edit in an upstream
//! crate rebuilds that crate but leaves downstream crates fresh, while a
//! public API change (or a proc-macro change) still propagates.

use cargo_test_support::Project;
use cargo_test_support::project;

use crate::prelude::*;

/// Builds a three-crate chain: `app` -> `lib_a` -> `lib_b`, all path
/// crates under one project root. With `app_is_bin`, `app` is a binary;
/// otherwise it is a library (for pure lib-chain cutoff scenarios).
fn chain_project(app_is_bin: bool) -> Project {
    let (app_path, app_src) = if app_is_bin {
        (
            "src/main.rs",
            "fn main() { println!(\"{}\", lib_a::a_fn()); }",
        )
    } else {
        ("src/lib.rs", "pub fn app_fn() -> u64 { lib_a::a_fn() }")
    };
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
        .file(app_path, app_src)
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

fn build_verbose(p: &Project) -> String {
    let mut cmd = p.cargo("build -v");
    let out = cmd.run();
    assert_eq!(out.code, Some(0));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[cargo_test]
fn private_edit_early_cutoff() {
    // Library-only chain: every unit is a non-linking rlib, so the whole
    // downstream chain may be cut off on a private-only edit.
    let p = chain_project(false);
    p.cargo("build").run();

    // Editing only a private function body in lib_b changes its object
    // code but not its `.rmeta` public metadata.
    // NOTE: the indentation must match `chain_project` exactly (apart from
    // the digit) so source spans in the metadata do not shift.
    p.change_file(
        "lib_b/src/lib.rs",
        r#"
            pub fn public_fn() -> u32 {
                private_helper()
            }

            fn private_helper() -> u32 {
                2
            }
            "#,
    );

    let stderr = build_verbose(&p);

    // lib_b itself rebuilds...
    assert!(
        stderr.contains("Compiling lib_b"),
        "expected lib_b to rebuild:\n{stderr}"
    );
    assert!(
        stderr.contains("--crate-name lib_b"),
        "expected rustc invocation for lib_b:\n{stderr}"
    );
    // ...but downstream crates are cut off and remain fresh (no rustc).
    assert!(
        stderr.contains("Fresh lib_a"),
        "expected lib_a to be fresh:\n{stderr}"
    );
    assert!(
        stderr.contains("Fresh app"),
        "expected app to be fresh:\n{stderr}"
    );
    assert!(
        !stderr.contains("--crate-name lib_a"),
        "lib_a must not be recompiled:\n{stderr}"
    );
    assert!(
        !stderr.contains("--crate-name app"),
        "app must not be recompiled:\n{stderr}"
    );
}

#[cargo_test]
fn public_api_edit_propagates() {
    let p = chain_project(true);
    p.cargo("build").run();

    // Changing a public signature changes lib_b's `.rmeta`, so the
    // cutoff gate must fall through to real compilation downstream.
    p.change_file(
        "lib_b/src/lib.rs",
        r#"
        pub fn public_fn() -> u64 {
            private_helper() as u64
        }

        fn private_helper() -> u32 {
            1
        }
        "#,
    );

    let stderr = build_verbose(&p);

    assert!(
        stderr.contains("--crate-name lib_b"),
        "expected rustc invocation for lib_b:\n{stderr}"
    );
    assert!(
        stderr.contains("--crate-name lib_a"),
        "expected lib_a to be recompiled after the public API change:\n{stderr}"
    );
    assert!(
        stderr.contains("--crate-name app"),
        "expected app to be recompiled after the public API change:\n{stderr}"
    );
    // Note: gate jobs print a "Fresh" progress line even when the gate
    // falls through to compiling, so the rustc invocation lines above are
    // the evidence that lib_a/app actually recompiled.
}

#[cargo_test]
fn binary_relinks_on_private_edit() {
    // With a binary at the end of the chain, the binary is never eligible
    // for early cutoff (it links upstream objects), and the fixpoint
    // consequently forces the intermediate library to recompile as well:
    // the final binary must relink cleanly (no E0460) and pick up the new
    // private behavior.
    let p = chain_project(true);
    p.cargo("build").run();

    let mut cmd = p.cargo("run --quiet");
    let out = cmd.run();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");

    // Private-only edit in lib_b (indentation must match `chain_project`
    // exactly, apart from the digit, so source spans do not shift).
    p.change_file(
        "lib_b/src/lib.rs",
        r#"
            pub fn public_fn() -> u32 {
                private_helper()
            }

            fn private_helper() -> u32 {
                2
            }
            "#,
    );

    // The build must succeed (no E0460): lib_a and app both recompile.
    let stderr = build_verbose(&p);
    assert!(
        stderr.contains("--crate-name lib_a"),
        "expected lib_a to recompile for the binary dependent:\n{stderr}"
    );
    assert!(
        stderr.contains("--crate-name app"),
        "expected app to recompile/relink:\n{stderr}"
    );

    // And the relinked binary produces the new private behavior.
    let mut cmd = p.cargo("run --quiet");
    let out = cmd.run();
    assert_eq!(out.code, Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");
}

#[cargo_test]
fn proc_macro_edit_always_propagates() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2015"

            [dependencies]
            lib_pm = { path = "lib_pm" }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
            lib_pm::make!();

            pub fn use_it() -> u32 {
                generated()
            }
            "#,
        )
        .file(
            "lib_pm/Cargo.toml",
            r#"
            [package]
            name = "lib_pm"
            version = "0.1.0"
            edition = "2015"

            [lib]
            proc-macro = true
            "#,
        )
        .file(
            "lib_pm/src/lib.rs",
            r#"
            extern crate proc_macro;

            use proc_macro::TokenStream;

            #[proc_macro]
            pub fn make(_input: TokenStream) -> TokenStream {
                "fn generated() -> u32 { 1 }".parse().unwrap()
            }
            "#,
        )
        .build();

    p.cargo("build").run();

    // Editing the proc-macro's emitted tokens must rebuild `app`: proc
    // macros emit no `.rmeta`, so there is no safe early cutoff.
    p.change_file(
        "lib_pm/src/lib.rs",
        r#"
        extern crate proc_macro;

        use proc_macro::TokenStream;

        #[proc_macro]
        pub fn make(_input: TokenStream) -> TokenStream {
            "fn generated() -> u32 { 2 }".parse().unwrap()
        }
        "#,
    );

    let stderr = build_verbose(&p);
    assert!(
        stderr.contains("--crate-name app"),
        "expected app to be recompiled after a proc-macro edit:\n{stderr}"
    );
    assert!(
        !stderr.contains("Fresh app"),
        "app must not be fresh after a proc-macro edit:\n{stderr}"
    );
}
