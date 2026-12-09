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

fn read_manifest(crate_name: &str) -> String {
    let path = workspace_root()
        .join("crates")
        .join(crate_name)
        .join("Cargo.toml");
    match fs::read_to_string(&path) {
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

fn is_dependency_table(table: &str) -> bool {
    matches!(
        table,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    ) || table.ends_with(".dependencies")
}

fn table_has_key(manifest: &str, table_name: &str, key: &str) -> bool {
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
        if let Some((candidate, _)) = line.split_once('=') {
            if candidate.trim() == key {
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
            in_dependency_table = is_dependency_table(table);
            continue;
        }
        if !in_dependency_table || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, _)) = line.split_once('=') {
            names.insert(name.trim().trim_matches('"').to_owned());
        }
    }
    names
}

fn assert_freya_dependencies(crate_name: &str, expected: &[&str]) {
    let manifest = read_manifest(crate_name);
    let expected: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    let actual: BTreeSet<String> = dependency_names(&manifest)
        .into_iter()
        .filter(|name| name.starts_with("freya-"))
        .collect();
    assert_eq!(
        actual, expected,
        "{crate_name} declares Freya dependencies outside its permitted direction"
    );
}

#[test]
fn workspace_crates_use_only_the_permitted_dependency_directions() {
    assert_freya_dependencies("freya-kernel", &[]);
    assert_freya_dependencies("freya-lua-host", &["freya-kernel"]);
    assert_freya_dependencies("freya-runtime", &["freya-kernel", "freya-lua-host"]);
    assert_freya_dependencies("freya-plugins", &["freya-kernel"]);
}

#[test]
fn workspace_crates_inherit_the_workspace_lint_configuration() {
    for crate_name in WORKSPACE_CRATES {
        let manifest = read_manifest(crate_name);
        assert!(
            table_has_key(&manifest, "lints", "workspace"),
            "{crate_name} must declare [lints] workspace = true"
        );
    }
}
