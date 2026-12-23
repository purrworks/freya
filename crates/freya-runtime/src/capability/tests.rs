//! Unit tests for the `capability/v1` request, grant and tool path DTOs.

use std::fmt;

use crate::capability::{
    CapabilityDeclaration, CapabilityGrant, CapabilityRequest, CapabilityVersion, EffectiveGrants,
    NetworkHost, StorageScope,
};
use crate::error::RuntimeErrorCode;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn host(value: &str) -> NetworkHost {
    expect_ok(NetworkHost::new(value), "valid network host")
}

#[test]
fn capability_version_uses_the_stable_capability_v1_spelling() {
    assert_eq!(CapabilityVersion::V1.as_str(), "capability/v1");
    assert_eq!(CapabilityVersion::CURRENT, CapabilityVersion::V1);
    assert_eq!(CapabilityVersion::CURRENT.to_string(), "capability/v1");
}

#[test]
fn storage_scopes_have_stable_spellings() {
    let scopes = [
        (StorageScope::App, "app"),
        (StorageScope::Instance, "instance"),
    ];
    for (scope, spelling) in scopes {
        assert_eq!(scope.as_str(), spelling);
        assert_eq!(scope.to_string(), spelling);
    }
}

#[test]
fn capability_requests_and_grants_have_stable_family_spellings() {
    let api = host("api.example.com");
    let requests = [
        (
            CapabilityRequest::Storage(StorageScope::App),
            "storage",
            CapabilityGrant::Storage(StorageScope::App),
        ),
        (
            CapabilityRequest::Network(api.clone()),
            "network",
            CapabilityGrant::Network(api),
        ),
        (
            CapabilityRequest::Process,
            "process",
            CapabilityGrant::Process,
        ),
        (
            CapabilityRequest::LocalAsset,
            "local_asset",
            CapabilityGrant::LocalAsset,
        ),
        (CapabilityRequest::Model, "model", CapabilityGrant::Model),
        (
            CapabilityRequest::ToolCall,
            "tool_call",
            CapabilityGrant::ToolCall,
        ),
    ];
    for (request, spelling, grant) in requests {
        assert_eq!(request.as_str(), spelling);
        assert_eq!(request.to_string(), spelling);
        assert_eq!(grant.as_str(), spelling);
        assert_eq!(grant.to_string(), spelling);
        assert!(grant.allows(&request));
        assert!(grant.clone().allows(&request.clone()));
    }
    assert_ne!(CapabilityRequest::Model, CapabilityRequest::ToolCall);
    assert_ne!(CapabilityGrant::Model, CapabilityGrant::ToolCall);
}

#[test]
fn network_hosts_accept_exact_lowercase_hostnames_only() {
    let valid = [
        "api.example.com",
        "localhost",
        "a-b.example.com",
        "127.0.0.1",
        "one.example.two.example",
    ];
    for value in valid {
        let parsed = host(value);
        assert_eq!(parsed.as_str(), value);
        assert_eq!(parsed.to_string(), value);
        assert_eq!(parsed.clone(), host(value));
    }
    let longest_label = "a".repeat(63);
    let longest_host = format!("{longest_label}.example");
    assert_eq!(
        expect_ok(NetworkHost::new(longest_host), "63-byte label")
            .as_str()
            .len(),
        71
    );
    let at_limit = format!("{}.{}", "a".repeat(63), "b".repeat(63));
    let labeled_host = format!("{at_limit}.{}", "c".repeat(63));
    let long = format!("{labeled_host}.{}", "d".repeat(61));
    assert_eq!(long.len(), NetworkHost::MAX_HOST_BYTES);
    assert_eq!(
        expect_ok(NetworkHost::new(long), "253-byte host")
            .as_str()
            .len(),
        NetworkHost::MAX_HOST_BYTES
    );

    let overlong_label = format!("{}.example.com", "a".repeat(64));
    let overlong_host = format!("{}.{}", "a".repeat(63), "b".repeat(63))
        + &format!(".{}", "c".repeat(63))
        + &format!(".{}", "d".repeat(62));
    assert_eq!(overlong_host.len(), NetworkHost::MAX_HOST_BYTES + 1);
    let invalid = [
        String::new(),
        "API.example.com".to_owned(),
        "https://api.example.com".to_owned(),
        "api.example.com:443".to_owned(),
        "api.example.com/v1".to_owned(),
        "*.example.com".to_owned(),
        "api.example.com.".to_owned(),
        "api..example.com".to_owned(),
        "-api.example.com".to_owned(),
        "api-.example.com".to_owned(),
        "api_example.com".to_owned(),
        "api example.com".to_owned(),
        overlong_label,
        overlong_host,
    ];
    for value in invalid {
        let error = expect_err(NetworkHost::new(value.clone()), "invalid network host");
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
        assert!(error.message().contains(&value));
    }
}

#[test]
fn declarations_deduplicate_requests_and_keep_stable_order() {
    let api = host("api.example.com");
    let declaration = CapabilityDeclaration::new([
        CapabilityRequest::Network(api.clone()),
        CapabilityRequest::Storage(StorageScope::App),
        CapabilityRequest::Network(api),
        CapabilityRequest::Model,
    ]);
    assert_eq!(declaration.version(), CapabilityVersion::CURRENT);
    assert_eq!(
        declaration.requests(),
        [
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Network(host("api.example.com")),
            CapabilityRequest::Model,
        ]
    );
    assert!(declaration.contains(&CapabilityRequest::Storage(StorageScope::App)));
    assert!(declaration.contains(&CapabilityRequest::Model));
    assert!(!declaration.contains(&CapabilityRequest::ToolCall));
    assert!(!declaration.is_empty());

    let empty = CapabilityDeclaration::default();
    assert!(empty.is_empty());
    assert_eq!(empty.requests(), []);
    assert_eq!(empty.version(), CapabilityVersion::V1);
}

#[test]
fn effective_grants_are_plain_data_and_match_exactly() {
    let api = host("api.example.com");
    let other = host("other.example.com");
    let grants = EffectiveGrants::new([
        CapabilityGrant::Network(api.clone()),
        CapabilityGrant::Storage(StorageScope::App),
        CapabilityGrant::Model,
        CapabilityGrant::Model,
    ]);
    assert_eq!(grants.version(), CapabilityVersion::CURRENT);
    assert_eq!(
        grants.grants(),
        [
            CapabilityGrant::Storage(StorageScope::App),
            CapabilityGrant::Network(api.clone()),
            CapabilityGrant::Model,
        ]
    );
    assert!(!grants.is_empty());
    assert!(grants.allows(&CapabilityRequest::Model));
    assert_eq!(
        grants.matching(&CapabilityRequest::Network(api)),
        Some(&CapabilityGrant::Network(host("api.example.com")))
    );
    assert!(!grants.allows(&CapabilityRequest::ToolCall));
    assert!(!grants.allows(&CapabilityRequest::LocalAsset));
    assert!(!grants.allows(&CapabilityRequest::Storage(StorageScope::Instance)));
    assert!(!grants.allows(&CapabilityRequest::Network(other.clone())));
    assert_eq!(grants.matching(&CapabilityRequest::Network(other)), None);

    let empty = EffectiveGrants::default();
    assert!(empty.is_empty());
    assert_eq!(empty.grants(), []);
    assert!(!empty.allows(&CapabilityRequest::Model));

    assert!(!CapabilityGrant::Storage(StorageScope::App)
        .allows(&CapabilityRequest::Storage(StorageScope::Instance)));
    assert!(!CapabilityGrant::Model.allows(&CapabilityRequest::ToolCall));
    assert!(!CapabilityGrant::ToolCall.allows(&CapabilityRequest::Model));
    assert!(!CapabilityGrant::Network(host("api.example.com"))
        .allows(&CapabilityRequest::Network(host("other.example.com"))));
}
