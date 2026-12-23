//! Workspace-level checks for Freya dependency direction and lint inheritance.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

struct WorkspaceMember {
    name: &'static str,
    path: &'static str,
}

static WORKSPACE_MEMBERS: [WorkspaceMember; 5] = [
    WorkspaceMember {
        name: "freya-kernel",
        path: "crates/freya-kernel",
    },
    WorkspaceMember {
        name: "freya-lua-host",
        path: "crates/freya-lua-host",
    },
    WorkspaceMember {
        name: "freya-capabilities",
        path: "crates/freya-capabilities",
    },
    WorkspaceMember {
        name: "freya-runtime",
        path: "crates/freya-runtime",
    },
    WorkspaceMember {
        name: "freya-rune",
        path: "projects/freya-rune",
    },
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn workspace_member(name: &str) -> &'static WorkspaceMember {
    for member in &WORKSPACE_MEMBERS {
        if member.name == name {
            return member;
        }
    }
    panic!("{name} must be listed in WORKSPACE_MEMBERS");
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

fn read_member_manifest(member: &WorkspaceMember) -> String {
    read_non_empty(&workspace_root().join(member.path).join("Cargo.toml"))
}

fn read_root_manifest() -> String {
    read_non_empty(&workspace_root().join("Cargo.toml"))
}

fn workspace_member_paths(manifest: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_workspace_section = false;
    let mut collecting = false;
    let mut array_depth = 0usize;

    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if !collecting && line.starts_with('[') && line.ends_with(']') {
            let table = line.trim_start_matches('[').trim_end_matches(']');
            in_workspace_section = table == "workspace";
            continue;
        }

        let segment = if collecting {
            line
        } else {
            if !in_workspace_section || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() != "members" {
                continue;
            }
            collecting = true;
            value.trim()
        };

        let mut in_string = false;
        let mut escaped = false;
        let mut current = String::new();
        for character in segment.chars() {
            if !in_string {
                match character {
                    '"' => {
                        in_string = true;
                        current.clear();
                    }
                    '[' => array_depth += 1,
                    ']' => array_depth = array_depth.saturating_sub(1),
                    '#' => break,
                    _ => {}
                }
                continue;
            }

            if escaped {
                current.push(character);
                escaped = false;
            } else {
                match character {
                    '\\' => escaped = true,
                    '"' => {
                        paths.push(std::mem::take(&mut current));
                        in_string = false;
                    }
                    other => current.push(other),
                }
            }
        }

        if collecting && array_depth == 0 {
            break;
        }
    }

    paths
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
    let mut inline_table_depth = 0usize;
    let mut names = BTreeSet::new();
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if inline_table_depth == 0 && line.starts_with('[') && line.ends_with(']') {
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
        if inline_table_depth == 0 {
            if let Some((name, value)) = line.split_once('=') {
                names.insert(clean_dependency_name(name));
                inline_table_depth += value.matches('{').count();
                inline_table_depth = inline_table_depth.saturating_sub(value.matches('}').count());
            }
        } else {
            inline_table_depth += line.matches('{').count();
            inline_table_depth = inline_table_depth.saturating_sub(line.matches('}').count());
        }
    }
    names
}

fn assert_workspace_members() {
    let manifest = read_root_manifest();
    let members = workspace_member_paths(&manifest);
    let expected: BTreeSet<&str> = WORKSPACE_MEMBERS.iter().map(|member| member.path).collect();

    assert_eq!(
        members.len(),
        WORKSPACE_MEMBERS.len(),
        "root workspace must declare every checked member and no others: found {members:?}"
    );
    let actual: BTreeSet<&str> = members.iter().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "root workspace member paths must match the checked members"
    );
    for member in &WORKSPACE_MEMBERS {
        let quoted = format!("\"{}\"", member.path);
        assert!(
            manifest.contains(&quoted),
            "root workspace members must contain {quoted}"
        );
    }
}

fn assert_dependencies(member_name: &str, expected: &[&str]) {
    let manifest = read_member_manifest(workspace_member(member_name));
    let expected: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    let actual = dependency_names(&manifest);
    assert_eq!(
        actual, expected,
        "{member_name} declares dependencies outside its permitted direction"
    );
}

#[test]
fn workspace_crates_use_only_the_permitted_dependency_directions() {
    assert_workspace_members();
    assert_dependencies("freya-kernel", &[]);
    assert_dependencies("freya-lua-host", &["mlua", "serde_json"]);
    assert_dependencies(
        "freya-runtime",
        &[
            "async-trait",
            "freya-kernel",
            "freya-lua-host",
            "freya-capabilities",
            "purr-kit",
            "serde_json",
            "tokio",
        ],
    );
    assert_dependencies(
        "freya-capabilities",
        &["async-trait", "freya-kernel", "purr-kit"],
    );
    assert_dependencies(
        "freya-rune",
        &["freya-capabilities", "freya-runtime", "rune"],
    );
}

#[test]
fn only_the_rune_desktop_adapter_declares_the_rune_dependency() {
    assert_workspace_members();

    let mut dependents = BTreeSet::new();
    for member in &WORKSPACE_MEMBERS {
        if dependency_names(&read_member_manifest(member)).contains("rune") {
            dependents.insert(member.name);
        }
    }

    let expected: BTreeSet<&str> = ["freya-rune"].into_iter().collect();
    assert_eq!(
        dependents, expected,
        "only freya-rune may declare the pinned rune dependency"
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

    for member in &WORKSPACE_MEMBERS {
        let manifest = read_member_manifest(member);
        assert!(
            table_has_value(&manifest, "lints", "workspace", "true"),
            "{} must declare [lints] workspace = true",
            member.name
        );
        assert!(
            table_has_value(&manifest, "package", "publish", "false"),
            "{} must not be publishable while it is only a scaffold",
            member.name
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
        "1.99.1"
    ));
    for member in &WORKSPACE_MEMBERS {
        let manifest = read_member_manifest(member);
        assert!(
            table_has_value(&manifest, "package", "rust-version.workspace", "true"),
            "{} must inherit the workspace rust-version",
            member.name
        );
    }
}

#[test]
fn dependency_table_spellings_are_not_ignored() {
    let manifests = [
        (
            "[dependencies.freya-kernel]\npath = \"../freya-kernel\"",
            "freya-kernel",
        ),
        (
            "[target.'cfg(windows)'.dependencies.freya-kernel]\npath = \"../freya-kernel\"",
            "freya-kernel",
        ),
        (
            "[dev-dependencies.freya-kernel]\npath = \"../freya-kernel\"",
            "freya-kernel",
        ),
        (
            "[target.'cfg(unix)'.build-dependencies.freya-kernel]\npath = \"../freya-kernel\"",
            "freya-kernel",
        ),
        (
            "[dependencies]\nfreya-runtime = { path = \"../../crates/freya-runtime\" }\nrune = { git = \"https://github.com/anomalyco/rune\", rev = \"b4a3bde\", default-features = false }",
            "rune",
        ),
        (
            "[dependencies]\nrune = {\n  git = \"https://github.com/anomalyco/rune\",\n  rev = \"b4a3bde\",\n}",
            "rune",
        ),
    ];
    for (manifest, expected) in manifests {
        assert!(
            dependency_names(manifest).contains(expected),
            "dependency table must be counted: {manifest}"
        );
    }

    let inline = dependency_names(manifests[4].0);
    assert_eq!(
        inline,
        BTreeSet::from(["freya-runtime".to_owned(), "rune".to_owned()]),
        "inline path and git table fields must not be read as dependency names"
    );

    let dotted = dependency_names(
        "[dependencies.rune]\ngit = \"https://github.com/anomalyco/rune\"\nrev = \"b4a3bde\"",
    );
    assert_eq!(
        dotted,
        BTreeSet::from(["rune".to_owned()]),
        "dotted dependency table fields must not be read as dependency names"
    );

    assert!(!table_has_value(
        "[lints]\nworkspace = false",
        "lints",
        "workspace",
        "true"
    ));
}
