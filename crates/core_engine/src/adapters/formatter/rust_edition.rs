//! Resolve the Rust edition of the crate that owns a source file.
//!
//! `cargo fmt` passes the package edition to rustfmt. A filter-mode rustfmt
//! reads the source from stdin and cannot find the manifest itself, so the
//! host resolves the edition and substitutes it for `{rust_edition}`.
//!
//! The nearest `Cargo.toml` with a `[package]` table owns the file. When the
//! package sets `edition.workspace = true`, the edition comes from
//! `[workspace.package]` in the nearest ancestor manifest with a `[workspace]`
//! table. A package without an edition, or a file outside any package, uses
//! 2015, the default of both Cargo and rustfmt.

use std::fs;
use std::path::Path;

/// Edition used when no manifest declares one.
pub const DEFAULT_RUST_EDITION: &str = "2015";

/// Placeholder substituted with the edition of the file's crate.
pub const RUST_EDITION_PLACEHOLDER: &str = "{rust_edition}";

/// Return the edition of the package that owns `file`.
pub fn rust_edition_for(file: &Path) -> String {
    let Some(start) = file.parent() else {
        return DEFAULT_RUST_EDITION.to_owned();
    };
    let Some((package_dir, package)) = nearest_table(start, "package") else {
        return DEFAULT_RUST_EDITION.to_owned();
    };
    match package.get("edition") {
        Some(toml::Value::String(edition)) => edition.clone(),
        Some(toml::Value::Table(edition)) if inherits(edition) => workspace_edition(package_dir),
        _ => DEFAULT_RUST_EDITION.to_owned(),
    }
}

fn inherits(edition: &toml::Table) -> bool {
    edition.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

/// Edition from `[workspace.package]` of the nearest workspace root at or above `package_dir`.
fn workspace_edition(package_dir: &Path) -> String {
    nearest_table(package_dir, "workspace")
        .and_then(|(_, workspace)| {
            workspace
                .get("package")?
                .get("edition")?
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_RUST_EDITION.to_owned())
}

/// The nearest `Cargo.toml` at or above `start` that has the top-level `table`,
/// with the directory that holds it.
fn nearest_table<'a>(start: &'a Path, table: &str) -> Option<(&'a Path, toml::Table)> {
    start.ancestors().find_map(|dir| {
        let text = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
        let mut manifest = text.parse::<toml::Table>().ok()?;
        match manifest.remove(table)? {
            toml::Value::Table(found) => Some((dir, found)),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn uses_the_edition_of_the_nearest_package() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[package]\nname = \"outer\"\nedition = \"2018\"\n",
        );
        write(
            &tmp.path().join("inner/Cargo.toml"),
            "[package]\nname = \"inner\"\nedition = \"2024\"\n",
        );
        let file = tmp.path().join("inner/src/nested/lib.rs");
        assert_eq!(rust_edition_for(&file), "2024");
        assert_eq!(rust_edition_for(&tmp.path().join("src/lib.rs")), "2018");
    }

    #[test]
    fn inherits_the_edition_from_the_workspace() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        write(
            &tmp.path().join("member/Cargo.toml"),
            "[package]\nname = \"member\"\nedition.workspace = true\n",
        );
        assert_eq!(
            rust_edition_for(&tmp.path().join("member/src/main.rs")),
            "2024"
        );
    }

    #[test]
    fn a_root_package_inherits_from_its_own_workspace_table() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[package]\nname = \"root\"\nedition.workspace = true\n\n[workspace.package]\nedition = \"2021\"\n",
        );
        assert_eq!(rust_edition_for(&tmp.path().join("src/lib.rs")), "2021");
    }

    #[test]
    fn falls_back_to_2015_like_cargo() {
        let tmp = tempdir().unwrap();
        assert_eq!(
            rust_edition_for(&tmp.path().join("loose.rs")),
            DEFAULT_RUST_EDITION
        );
        write(
            &tmp.path().join("pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\n",
        );
        assert_eq!(
            rust_edition_for(&tmp.path().join("pkg/src/lib.rs")),
            DEFAULT_RUST_EDITION
        );
        write(&tmp.path().join("broken/Cargo.toml"), "[package\n");
        assert_eq!(
            rust_edition_for(&tmp.path().join("broken/src/lib.rs")),
            DEFAULT_RUST_EDITION
        );
    }
}
