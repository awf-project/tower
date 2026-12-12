//! The seeded rustfmt formatter agrees with `cargo fmt` on Cargo layouts where
//! the edition is not the one of the nearest `[package]`.
//!
//! Each test formats one file through `FormatWorker` with the real rustfmt
//! and the seeded `["rustfmt", "--edition", "{rust_edition}"]` argv, then
//! checks that `cargo fmt --check` on the owning manifest accepts the result.
//! In the 2024 style edition rustfmt sorts `{stdout, Write}` as
//! `{Write, stdout}`, which makes a wrong edition visible.

#![allow(clippy::pedantic)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use core_engine::adapters::config::{FormatterConfig, FormatterMode, ToolConfig};
use core_engine::adapters::formatter::worker::{FormatJob, FormatWorker};
use tempfile::tempdir;

const UNSORTED: &str =
    "use std::io::{stdout, Write};\n\npub fn f() {\n    let _ = stdout().flush();\n}\n";
const SORTED_2024: &str = "use std::io::{Write, stdout};\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Format `relative` under `root` with the seeded rustfmt tool and return the
/// file content afterwards.
fn format(root: &Path, relative: &str) -> String {
    let tool = ToolConfig {
        mode: FormatterMode::Filter,
        argv: ["rustfmt", "--edition", "{rust_edition}"]
            .map(str::to_owned)
            .to_vec(),
        extensions: vec!["rs".to_owned()],
        timeout_secs: None,
    };
    let worker = FormatWorker {
        echo_set: Arc::new(Mutex::new(HashMap::new())),
        config: Arc::new(FormatterConfig {
            tools: BTreeMap::from([("rustfmt".to_owned(), tool)]),
        }),
        workspace_root: Arc::new(PathBuf::from(root)),
    };
    let ok = worker.run(&FormatJob {
        path: relative.to_owned(),
        timeout: None,
    });
    assert!(ok, "rustfmt must accept {relative}");
    fs::read_to_string(root.join(relative)).unwrap()
}

fn assert_cargo_fmt_accepts(manifest: &Path) {
    let output = Command::new("cargo")
        .args(["fmt", "--check", "--manifest-path"])
        .arg(manifest)
        .output()
        .expect("cargo fmt runs");
    assert!(
        output.status.success(),
        "cargo fmt --check rejects the formatted file:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn explicit_workspace_root() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("root/Cargo.toml"),
        "[workspace]\nmembers = [\"../member\"]\nresolver = \"3\"\n\n[workspace.package]\nedition = \"2024\"\n",
    );
    write(
        &root.join("member/Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nworkspace = \"../root\"\nedition.workspace = true\n",
    );
    write(&root.join("member/src/lib.rs"), UNSORTED);

    assert!(format(root, "member/src/lib.rs").starts_with(SORTED_2024));
    assert_cargo_fmt_accepts(&root.join("member/Cargo.toml"));
}

#[test]
fn target_source_outside_the_package_directory() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("pkg/Cargo.toml"),
        "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\npath = \"../shared/lib.rs\"\n",
    );
    write(&root.join("shared/lib.rs"), UNSORTED);

    assert!(format(root, "shared/lib.rs").starts_with(SORTED_2024));
    assert_cargo_fmt_accepts(&root.join("pkg/Cargo.toml"));
}

#[test]
fn target_specific_edition() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("pkg/Cargo.toml"),
        "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nedition = \"2024\"\n",
    );
    write(&root.join("pkg/src/lib.rs"), UNSORTED);

    assert!(format(root, "pkg/src/lib.rs").starts_with(SORTED_2024));
    assert_cargo_fmt_accepts(&root.join("pkg/Cargo.toml"));
}

#[test]
fn legacy_project_table() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("pkg/Cargo.toml"),
        "[project]\nname = \"legacy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    // `async fn` does not parse as edition 2015, so a wrong edition makes
    // rustfmt fail and leaves the file untouched.
    write(&root.join("pkg/src/lib.rs"), "pub async fn f( ) {}\n");

    assert_eq!(format(root, "pkg/src/lib.rs"), "pub async fn f() {}\n");
    assert_cargo_fmt_accepts(&root.join("pkg/Cargo.toml"));
}
