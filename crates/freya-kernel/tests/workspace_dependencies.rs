//! Workspace-level checks for Freya dependency direction and lint inheritance.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const WORKSPACE_CRATES: [&str; 4] = [
    "freya-kernel",
    "freya-lua-host",
    "freya-plugins",
    "freya-runtime",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn read_non_empty(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(manifest) => {
            assert!(
                !manifest.trim().is_empty(),
                "{} must not be empty",
                path.display()
            );
            manifest
        }
        Err(error) => panic!("failed to read {}: {error}", path.display()),
    }
}

fn read_manifest(crate_name: &str) -> String {
    read_non_empty(
        &workspace_root()
            .join("crates")
            .join(crate_name)
            .join("Cargo.toml"),
    )
}

fn read_root_manifest() -> String {
    read_non_empty(&workspace_root().join("Cargo.toml"))
}

fn is_dependency_table(table: &str) -> bool {
    matches!(
        table,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    ) || table.ends_with(".dependencies")
        || table.ends_with(".dev-dependencies")
        || table.ends_with(".build-dependencies")
}

fn clean_dependency_name(name: &str) -> String {
    name.trim().trim_matches('"').trim_matches('\'').to_owned()
}

fn dependency_name_from_table(table: &str) -> Option<String> {
    for prefix in ["dependencies.", "dev-dependencies.", "build-dependencies."] {
        if let Some(name) = table.strip_prefix(prefix) {
            return (!name.is_empty()).then(|| clean_dependency_name(name));
        }
    }

    for marker in [
        ".dependencies.",
        ".dev-dependencies.",
        ".build-dependencies.",
    ] {
        if let Some(index) = table.find(marker) {
            let name = &table[index + marker.len()..];
            return (!name.is_empty()).then(|| clean_dependency_name(name));
        }
    }
    None
}

fn table_has_value(manifest: &str, table_name: &str, key: &str, expected: &str) -> bool {
    let mut in_table = false;
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let table = line.trim_start_matches('[').trim_end_matches(']');
            in_table = table == table_name;
            continue;
        }
        if !in_table {
            continue;
        }
        if let Some((candidate, value)) = line.split_once('=') {
            let value = value.trim().trim_matches('"');
            if candidate.trim() == key && value == expected {
                return true;
            }
        }
    }
    false
}

fn dependency_names(manifest: &str) -> BTreeSet<String> {
    let mut in_dependency_table = false;
    let mut names = BTreeSet::new();
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let table = line.trim_start_matches('[').trim_end_matches(']');
            if let Some(name) = dependency_name_from_table(table) {
                names.insert(name);
            }
            in_dependency_table = is_dependency_table(table);
            continue;
        }
        if !in_dependency_table || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, _)) = line.split_once('=') {
            names.insert(clean_dependency_name(name));
        }
    }
    names
}

fn assert_workspace_members() {
    let manifest = read_root_manifest();
    for crate_name in WORKSPACE_CRATES {
        let member = format!("\"crates/{crate_name}\"");
        assert!(
            manifest.contains(&member),
            "root workspace members must contain {member}"
        );
    }
    assert_eq!(
        manifest.matches("\"crates/").count(),
        WORKSPACE_CRATES.len(),
        "every crates/ workspace member must be covered by these checks"
    );
}

fn assert_dependencies(crate_name: &str, expected: &[&str]) {
    let manifest = read_manifest(crate_name);
    let expected: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    let actual = dependency_names(&manifest);
    assert_eq!(
        actual, expected,
        "{crate_name} declares dependencies outside its permitted direction"
    );
}

#[test]
fn workspace_crates_use_only_the_permitted_dependency_directions() {
    assert_workspace_members();
    assert_dependencies("freya-kernel", &[]);
    assert_dependencies(
        "freya-lua-host",
        &[
            "async-trait",
            "freya-kernel",
            "mlua",
            "purr-kit",
            "serde_json",
        ],
    );
    assert_dependencies(
        "freya-runtime",
        &[
            "freya-kernel",
            "freya-lua-host",
            "freya-plugins",
            "purr-kit",
            "serde_json",
            "tokio",
        ],
    );
    assert_dependencies(
        "freya-plugins",
        &["async-trait", "freya-kernel", "purr-kit"],
    );
}

#[test]
fn workspace_crates_inherit_the_workspace_lint_configuration() {
    let root = read_root_manifest();
    for (table, key, value) in [
        ("workspace.lints.rust", "missing_docs", "deny"),
        ("workspace.lints.rust", "unsafe_code", "forbid"),
        ("workspace.lints.clippy", "expect_used", "deny"),
        ("workspace.lints.clippy", "unwrap_used", "deny"),
    ] {
        assert!(
            table_has_value(&root, table, key, value),
            "root [{table}] must set {key} = {value}"
        );
    }

    for crate_name in WORKSPACE_CRATES {
        let manifest = read_manifest(crate_name);
        assert!(
            table_has_value(&manifest, "lints", "workspace", "true"),
            "{crate_name} must declare [lints] workspace = true"
        );
        assert!(
            table_has_value(&manifest, "package", "publish", "false"),
            "{crate_name} must not be publishable while it is only a scaffold"
        );
    }
}

#[test]
fn workspace_crates_share_the_verified_msrv() {
    let root = read_root_manifest();
    assert!(table_has_value(
        &root,
        "workspace.package",
        "rust-version",
        "1.90"
    ));
    for crate_name in WORKSPACE_CRATES {
        let manifest = read_manifest(crate_name);
        assert!(
            table_has_value(&manifest, "package", "rust-version.workspace", "true"),
            "{crate_name} must inherit the workspace rust-version"
        );
    }
}

#[test]
fn dependency_table_spellings_are_not_ignored() {
    for manifest in [
        "[dependencies.freya-kernel]\npath = \"../freya-kernel\"",
        "[target.'cfg(windows)'.dependencies.freya-kernel]\npath = \"../freya-kernel\"",
        "[dev-dependencies.freya-kernel]\npath = \"../freya-kernel\"",
        "[target.'cfg(unix)'.build-dependencies.freya-kernel]\npath = \"../freya-kernel\"",
    ] {
        assert!(
            dependency_names(manifest).contains("freya-kernel"),
            "dependency table must be counted: {manifest}"
        );
    }

    assert!(!table_has_value(
        "[lints]\nworkspace = false",
        "lints",
        "workspace",
        "true"
    ));
}
