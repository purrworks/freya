//! Architecture contract test for the capability crate's purr-kit feature use.
//!
//! The workspace gate `scripts/check_features.py` verifies the resolved
//! dependency graph; this test states the crate-level half of the same rule so
//! a provider feature or transport dependency cannot be added silently.

use std::fs;
use std::path::Path;

#[test]
fn purr_kit_is_consumed_without_provider_or_default_features() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let manifest = match fs::read_to_string(&manifest_path) {
        Ok(manifest) => manifest,
        Err(error) => panic!("failed to read {}: {error}", manifest_path.display()),
    };
    assert!(
        !manifest.trim().is_empty(),
        "the manifest must not be empty"
    );

    let purr_lines: Vec<&str> = manifest
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("purr-kit =") || line.starts_with("purr-kit="))
        .collect();
    assert_eq!(
        purr_lines.len(),
        1,
        "expected exactly one inline purr-kit dependency: found {purr_lines:?}"
    );
    let line = purr_lines[0];
    assert!(
        line.contains("default-features = false"),
        "purr-kit must disable default features: {line}"
    );
    let without_default_features = line.replace("default-features = false", "");
    assert!(
        !without_default_features.contains("features"),
        "purr-kit must not enable a default or provider feature: {line}"
    );

    for transport in ["reqwest", "hyper", "rustls", "eventsource-stream"] {
        let declared = manifest.lines().map(str::trim).any(|line| {
            line.starts_with(&format!("{transport} ="))
                || line.starts_with(&format!("{transport}="))
                || line == format!("[dependencies.{transport}]")
        });
        assert!(
            !declared,
            "freya-capabilities must not add a {transport} transport dependency without approved feature-contract changes"
        );
    }
}
