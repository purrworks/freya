//! Contract tests for the `capability/v1` request/grant model and the
//! Host Capability Broker.
//!
//! These tests drive the public capability API from outside the crate. They
//! assert the authority rules the model exists to preserve: declared manifest
//! requests never grant authority, host approval accepts only declared
//! requests, grants never widen across capabilities or parameters, checks fail
//! closed with stable codes, unload/reload/stop revocation is terminal for the
//! revoked identity, caller identity comes from `CallContext` without adding a
//! callee's grants, and broker-mediated Lua tools remain separate from direct
//! purr-kit bindings.

use std::fmt;

use freya_kernel::{Generation, Scope, ScopeId};
use freya_runtime::{
    CallContext, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, CapabilitySubject,
    HostCapabilityBroker, NetworkHost, RuntimeError, RuntimeErrorCode, StorageScope,
    ToolCapabilityPath,
};
use purr_kit::tool::{Capability, CapabilitySlot};

trait ProbeCapability: Send + Sync {}

impl Capability for dyn ProbeCapability {
    const NAME: &'static str = "freya.capability.test.probe";
}

const PROBE_SLOT: CapabilitySlot = <dyn ProbeCapability as Capability>::SLOT;
static PROBE_WHITELIST: &[CapabilitySlot] = &[PROBE_SLOT];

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

fn expect_code<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode, context: &str) {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected denial code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty denial message"
    );
}

fn host(value: &str) -> NetworkHost {
    expect_ok(NetworkHost::new(value), "valid network host")
}

fn network_request(value: &str) -> CapabilityRequest {
    CapabilityRequest::Network(host(value))
}

fn network_grant(value: &str) -> CapabilityGrant {
    CapabilityGrant::Network(host(value))
}

fn call_context(app: &str, instance: &str, plugin: &str) -> CallContext {
    CallContext::new()
        .with_app(app)
        .with_instance(instance)
        .with_plugin(plugin)
}

fn resolve_subject(
    instance: &str,
    plugin: &str,
    generation: Generation,
    scope_id: ScopeId,
) -> CapabilitySubject {
    let context = call_context("purrworks.research", instance, plugin);
    expect_ok(
        CapabilitySubject::from_call_context(&context, generation, scope_id),
        "resolve subject",
    )
}

fn declare_and_approve(
    broker: &mut HostCapabilityBroker,
    subject: &CapabilitySubject,
    requests: impl IntoIterator<Item = CapabilityRequest>,
    grants: impl IntoIterator<Item = CapabilityGrant>,
) {
    expect_ok(
        broker.declare(subject, CapabilityDeclaration::new(requests)),
        "declare requests",
    );
    let _effective = expect_ok(broker.approve(subject, grants), "approve grants");
}

#[test]
fn missing_caller_identity_fails_closed_before_any_check() {
    let scope = Scope::new_root();
    let generation = Generation::allocate();
    let incomplete = [
        CallContext::new(),
        CallContext::new()
            .with_app("purrworks.research")
            .with_plugin("purrworks.research"),
        CallContext::new()
            .with_instance("freya.instance.1")
            .with_plugin("purrworks.research"),
        CallContext::new()
            .with_app("purrworks.research")
            .with_instance("freya.instance.1"),
        call_context("", "freya.instance.1", "purrworks.research"),
        call_context("purrworks.research", "", "purrworks.research"),
        call_context("purrworks.research", "freya.instance.1", ""),
    ];
    for context in incomplete {
        expect_code(
            CapabilitySubject::from_call_context(&context, generation, scope.id()),
            RuntimeErrorCode::CapabilityDenied,
            "missing caller identity",
        );
    }

    let resolved = resolve_subject(
        "freya.instance.1",
        "purrworks.research",
        generation,
        scope.id(),
    );
    assert_eq!(resolved.app_id().as_str(), "purrworks.research");
    assert_eq!(resolved.instance_id().as_str(), "freya.instance.1");
    assert_eq!(resolved.plugin_id().as_str(), "purrworks.research");
    assert_eq!(resolved.generation(), generation);
    assert_eq!(resolved.scope_id(), scope.id());
}

#[test]
fn subjects_are_bound_to_instance_plugin_generation_and_scope() {
    let scope_one = Scope::new_root();
    let scope_two = Scope::new_root();
    let generation = Generation::allocate();
    let base = resolve_subject(
        "freya.instance.5",
        "purrworks.research",
        generation,
        scope_one.id(),
    );
    let same = resolve_subject(
        "freya.instance.5",
        "purrworks.research",
        generation,
        scope_one.id(),
    );
    assert_eq!(base, same);

    let other_generation = resolve_subject(
        "freya.instance.5",
        "purrworks.research",
        Generation::allocate(),
        scope_one.id(),
    );
    let other_plugin = resolve_subject(
        "freya.instance.5",
        "purrworks.plugin.other",
        generation,
        scope_one.id(),
    );
    let other_instance = resolve_subject(
        "freya.instance.6",
        "purrworks.research",
        generation,
        scope_one.id(),
    );
    let other_scope = resolve_subject(
        "freya.instance.5",
        "purrworks.research",
        generation,
        scope_two.id(),
    );
    for other in [
        &other_generation,
        &other_plugin,
        &other_instance,
        &other_scope,
    ] {
        assert_ne!(&base, other);
    }

    let mut broker = HostCapabilityBroker::new();
    declare_and_approve(
        &mut broker,
        &base,
        [CapabilityRequest::Model],
        [CapabilityGrant::Model],
    );
    expect_ok(
        broker.check(&base, &CapabilityRequest::Model),
        "base subject grant",
    );
    for other in [other_generation, other_plugin, other_instance, other_scope] {
        expect_code(
            broker.check(&other, &CapabilityRequest::Model),
            RuntimeErrorCode::CapabilityUndeclared,
            "a different identity component must not share the grant",
        );
    }
}

#[test]
fn manifest_requests_never_grant_authority_without_host_approval() {
    let scope = Scope::new_root();
    let subject = resolve_subject(
        "freya.instance.10",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    let mut broker = HostCapabilityBroker::new();
    let declaration = CapabilityDeclaration::new([
        CapabilityRequest::Storage(StorageScope::App),
        network_request("api.example.com"),
        CapabilityRequest::Model,
    ]);
    expect_ok(
        broker.declare(&subject, declaration),
        "declare manifest requests",
    );

    assert!(broker.effective_grants(&subject).is_empty());
    let unknown = resolve_subject(
        "freya.instance.99",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    expect_code(
        broker.check(&unknown, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityUndeclared,
        "an empty broker has no declaration for the subject",
    );
    expect_code(
        broker.check(&subject, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityDenied,
        "declared but unapproved capability",
    );
    expect_code(
        broker.check(&subject, &CapabilityRequest::ToolCall),
        RuntimeErrorCode::CapabilityUndeclared,
        "undeclared capability",
    );
    expect_code(
        broker.approve(&subject, [CapabilityGrant::LocalAsset]),
        RuntimeErrorCode::CapabilityUndeclared,
        "approval of undeclared capability",
    );
    assert!(broker.effective_grants(&subject).is_empty());
    expect_code(
        broker.check(&subject, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityDenied,
        "still unapproved after rejected approval",
    );

    let effective = expect_ok(
        broker.approve(&subject, [CapabilityGrant::Model]),
        "approve declared model capability",
    );
    assert_eq!(effective.grants(), [CapabilityGrant::Model]);
    assert_eq!(
        expect_ok(
            broker.check(&subject, &CapabilityRequest::Model),
            "approved capability check"
        ),
        CapabilityGrant::Model
    );
    assert_eq!(
        broker.effective_grants(&subject).grants(),
        [CapabilityGrant::Model]
    );
}

#[test]
fn host_approval_is_atomic_and_accepts_only_declared_requests() {
    let scope = Scope::new_root();
    let subject = resolve_subject(
        "freya.instance.11",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    let mut broker = HostCapabilityBroker::new();
    expect_ok(
        broker.declare(
            &subject,
            CapabilityDeclaration::new([
                CapabilityRequest::Storage(StorageScope::App),
                network_request("api.example.com"),
            ]),
        ),
        "declare storage and network",
    );

    expect_code(
        broker.approve(
            &subject,
            [
                CapabilityGrant::Storage(StorageScope::App),
                CapabilityGrant::LocalAsset,
            ],
        ),
        RuntimeErrorCode::CapabilityUndeclared,
        "mixed approval containing an undeclared grant",
    );
    assert!(
        broker.effective_grants(&subject).is_empty(),
        "a rejected approval must record none of its grants"
    );
    expect_code(
        broker.check(&subject, &CapabilityRequest::Storage(StorageScope::App)),
        RuntimeErrorCode::CapabilityDenied,
        "declared storage stays denied after an atomic rejection",
    );

    let effective = expect_ok(
        broker.approve(&subject, [CapabilityGrant::Storage(StorageScope::App)]),
        "approve only storage",
    );
    assert_eq!(
        effective.grants(),
        [CapabilityGrant::Storage(StorageScope::App)]
    );
    expect_code(
        broker.check(&subject, &network_request("api.example.com")),
        RuntimeErrorCode::CapabilityDenied,
        "declared network stays denied until approved",
    );

    let effective = expect_ok(
        broker.approve(&subject, [network_grant("api.example.com")]),
        "approve network",
    );
    assert_eq!(
        effective.grants(),
        [
            CapabilityGrant::Storage(StorageScope::App),
            network_grant("api.example.com"),
        ]
    );
    expect_ok(
        broker.check(&subject, &network_request("api.example.com")),
        "approved network check",
    );
    let idempotent = expect_ok(
        broker.approve(&subject, [CapabilityGrant::Storage(StorageScope::App)]),
        "repeated approval",
    );
    assert_eq!(idempotent.grants().len(), 2);
}

#[test]
fn effective_grants_never_widen_across_capabilities_scopes_or_hosts() {
    let scope = Scope::new_root();
    let subject = resolve_subject(
        "freya.instance.12",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    let mut broker = HostCapabilityBroker::new();
    declare_and_approve(
        &mut broker,
        &subject,
        [
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Storage(StorageScope::Instance),
            network_request("api.example.com"),
            network_request("other.example.com"),
            CapabilityRequest::Process,
            CapabilityRequest::LocalAsset,
            CapabilityRequest::Model,
            CapabilityRequest::ToolCall,
        ],
        [
            CapabilityGrant::Storage(StorageScope::App),
            network_grant("api.example.com"),
            CapabilityGrant::Model,
        ],
    );

    expect_ok(
        broker.check(&subject, &CapabilityRequest::Storage(StorageScope::App)),
        "approved app storage",
    );
    expect_ok(
        broker.check(&subject, &network_request("api.example.com")),
        "approved network host",
    );
    expect_ok(
        broker.check(&subject, &CapabilityRequest::Model),
        "approved model",
    );

    expect_code(
        broker.check(
            &subject,
            &CapabilityRequest::Storage(StorageScope::Instance),
        ),
        RuntimeErrorCode::CapabilityDenied,
        "app storage grant must not widen to instance storage",
    );
    expect_code(
        broker.check(&subject, &network_request("other.example.com")),
        RuntimeErrorCode::CapabilityDenied,
        "network grant must not widen to another host",
    );
    expect_code(
        broker.check(&subject, &network_request("unlisted.example.com")),
        RuntimeErrorCode::CapabilityUndeclared,
        "unlisted host is undeclared",
    );
    for request in [
        CapabilityRequest::Process,
        CapabilityRequest::LocalAsset,
        CapabilityRequest::ToolCall,
    ] {
        expect_code(
            broker.check(&subject, &request),
            RuntimeErrorCode::CapabilityDenied,
            "declared but unapproved capability must stay denied",
        );
    }

    let effective = broker.effective_grants(&subject);
    assert_eq!(effective.grants().len(), 3);
    assert!(effective.allows(&CapabilityRequest::Model));
    assert!(!effective.allows(&CapabilityRequest::ToolCall));
    assert!(!effective.allows(&CapabilityRequest::Process));
    assert!(!effective.allows(&CapabilityRequest::Storage(StorageScope::Instance)));
    assert!(!effective.allows(&network_request("other.example.com")));
    assert_eq!(
        effective.matching(&CapabilityRequest::Model),
        Some(&CapabilityGrant::Model)
    );
}

#[test]
fn redeclaring_a_live_subject_drops_approvals_outside_the_new_declaration() {
    let scope = Scope::new_root();
    let subject = resolve_subject(
        "freya.instance.13",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    let mut broker = HostCapabilityBroker::new();
    declare_and_approve(
        &mut broker,
        &subject,
        [
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Model,
        ],
        [
            CapabilityGrant::Storage(StorageScope::App),
            CapabilityGrant::Model,
        ],
    );
    assert_eq!(broker.effective_grants(&subject).grants().len(), 2);

    expect_ok(
        broker.declare(
            &subject,
            CapabilityDeclaration::new([CapabilityRequest::Storage(StorageScope::App)]),
        ),
        "narrow the declaration",
    );
    assert_eq!(
        broker.effective_grants(&subject).grants(),
        [CapabilityGrant::Storage(StorageScope::App)]
    );
    expect_code(
        broker.check(&subject, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityUndeclared,
        "a removed request is undeclared again",
    );

    expect_ok(
        broker.declare(
            &subject,
            CapabilityDeclaration::new([
                CapabilityRequest::Storage(StorageScope::App),
                CapabilityRequest::Model,
            ]),
        ),
        "redeclare model",
    );
    expect_code(
        broker.check(&subject, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityDenied,
        "a removed approval is not restored by redeclaration",
    );
}

#[test]
fn unload_reload_and_stop_revocation_are_terminal_for_the_revoked_identity() {
    let scope_one = Scope::new_root();
    let scope_two = Scope::new_root();
    let mut broker = HostCapabilityBroker::new();

    let first_activation = resolve_subject(
        "freya.instance.20",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_one.id(),
    );
    let reloaded_activation = resolve_subject(
        "freya.instance.20",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_one.id(),
    );
    let sibling_plugin = resolve_subject(
        "freya.instance.20",
        "purrworks.plugin.q",
        Generation::allocate(),
        scope_one.id(),
    );
    let other_instance = resolve_subject(
        "freya.instance.21",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_two.id(),
    );
    for activation in [
        &first_activation,
        &reloaded_activation,
        &sibling_plugin,
        &other_instance,
    ] {
        declare_and_approve(
            &mut broker,
            activation,
            [CapabilityRequest::Model],
            [CapabilityGrant::Model],
        );
    }

    assert!(broker.revoke_subject(&first_activation));
    assert!(!broker.revoke_subject(&first_activation));
    expect_code(
        broker.check(&first_activation, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "explicitly revoked subject check",
    );
    expect_code(
        broker.declare(
            &first_activation,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "revoked subject redeclaration",
    );
    expect_code(
        broker.approve(&first_activation, [CapabilityGrant::Model]),
        RuntimeErrorCode::CapabilityRevoked,
        "revoked subject reapproval",
    );
    assert!(broker.effective_grants(&first_activation).is_empty());

    assert_eq!(
        broker.revoke_plugin(first_activation.instance_id(), first_activation.plugin_id()),
        1
    );
    assert_eq!(
        broker.revoke_plugin(first_activation.instance_id(), first_activation.plugin_id()),
        0
    );
    expect_code(
        broker.check(&reloaded_activation, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "old generation after reload revocation",
    );
    expect_ok(
        broker.check(&sibling_plugin, &CapabilityRequest::Model),
        "sibling plugin keeps its own grant",
    );
    expect_ok(
        broker.check(&other_instance, &CapabilityRequest::Model),
        "other instance keeps its own grant",
    );

    let new_activation = resolve_subject(
        "freya.instance.20",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_one.id(),
    );
    declare_and_approve(
        &mut broker,
        &new_activation,
        [CapabilityRequest::Model],
        [CapabilityGrant::Model],
    );
    expect_ok(
        broker.check(&new_activation, &CapabilityRequest::Model),
        "reloaded generation declares and approves fresh authority",
    );
    expect_code(
        broker.check(&first_activation, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "old generation stays revoked after reload",
    );

    assert_eq!(broker.revoke_instance(first_activation.instance_id()), 2);
    assert_eq!(broker.revoke_instance(first_activation.instance_id()), 0);
    expect_code(
        broker.check(&sibling_plugin, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "plugin in stopped instance",
    );
    expect_code(
        broker.check(&new_activation, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "reloaded activation in stopped instance",
    );
    expect_ok(
        broker.check(&other_instance, &CapabilityRequest::Model),
        "other instance is unaffected by stop",
    );
    let after_stop = resolve_subject(
        "freya.instance.20",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_one.id(),
    );
    expect_code(
        broker.declare(
            &after_stop,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "a stopped instance cannot declare new authority",
    );

    assert_eq!(broker.revoke_scope(scope_two.id()), 1);
    assert_eq!(broker.revoke_scope(scope_two.id()), 0);
    expect_code(
        broker.check(&other_instance, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityRevoked,
        "subject in closed scope",
    );
    let closed_scope_activation = resolve_subject(
        "freya.instance.22",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_two.id(),
    );
    expect_code(
        broker.declare(
            &closed_scope_activation,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "a closed scope cannot declare new authority",
    );

    let unknown_activation = resolve_subject(
        "freya.instance.23",
        "purrworks.plugin.p",
        Generation::allocate(),
        scope_one.id(),
    );
    assert!(!broker.revoke_subject(&unknown_activation));
    expect_code(
        broker.declare(
            &unknown_activation,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        RuntimeErrorCode::CapabilityRevoked,
        "revoking an unknown subject still tombstones a late declaration",
    );
}

#[test]
fn caller_identity_comes_from_call_context_and_callee_grants_never_widen_the_caller() {
    let scope = Scope::new_root();
    let instance = "freya.instance.30";
    let generation = Generation::allocate();
    let caller = resolve_subject(instance, "purrworks.research", generation, scope.id());
    let callee = resolve_subject(
        instance,
        "purrworks.search",
        Generation::allocate(),
        scope.id(),
    );

    let mut broker = HostCapabilityBroker::new();
    declare_and_approve(
        &mut broker,
        &caller,
        [CapabilityRequest::Model],
        [CapabilityGrant::Model],
    );
    declare_and_approve(
        &mut broker,
        &callee,
        [
            network_request("api.example.com"),
            CapabilityRequest::Process,
        ],
        [network_grant("api.example.com"), CapabilityGrant::Process],
    );

    expect_ok(
        broker.check(&caller, &CapabilityRequest::Model),
        "caller model grant",
    );
    expect_code(
        broker.check(&caller, &network_request("api.example.com")),
        RuntimeErrorCode::CapabilityUndeclared,
        "callee network grant must not widen the caller",
    );
    expect_code(
        broker.check(&caller, &CapabilityRequest::Process),
        RuntimeErrorCode::CapabilityUndeclared,
        "callee process grant must not widen the caller",
    );
    assert!(!broker
        .effective_grants(&caller)
        .allows(&network_request("api.example.com")));
    expect_ok(
        broker.check(&callee, &network_request("api.example.com")),
        "callee keeps its own network grant",
    );
    expect_code(
        broker.check(&callee, &CapabilityRequest::Model),
        RuntimeErrorCode::CapabilityUndeclared,
        "caller model grant must not widen the callee",
    );

    let resolved = call_context("purrworks.research", instance, "purrworks.research");
    let resolved = expect_ok(
        CapabilitySubject::from_call_context(&resolved, generation, scope.id()),
        "resolve caller subject",
    );
    assert_eq!(resolved, caller);
    assert_eq!(resolved.plugin_id().as_str(), "purrworks.research");
}

#[test]
fn source_tools_and_direct_binding_tools_follow_distinct_authority_paths() {
    let broker_mediated = ToolCapabilityPath::BrokerMediated;
    assert!(broker_mediated.is_broker_mediated());
    assert!(broker_mediated.direct_binding_slots().is_empty());

    let direct_binding = ToolCapabilityPath::DirectBinding(PROBE_WHITELIST);
    assert!(!direct_binding.is_broker_mediated());
    assert_eq!(direct_binding.direct_binding_slots(), PROBE_WHITELIST);
    assert_eq!(direct_binding.direct_binding_slots().len(), 1);
    assert_eq!(
        direct_binding.direct_binding_slots()[0].name(),
        "freya.capability.test.probe"
    );
    assert_ne!(direct_binding, broker_mediated);

    let scope = Scope::new_root();
    let subject = resolve_subject(
        "freya.instance.40",
        "purrworks.research",
        Generation::allocate(),
        scope.id(),
    );
    let mut broker = HostCapabilityBroker::new();
    declare_and_approve(
        &mut broker,
        &subject,
        [CapabilityRequest::ToolCall],
        [CapabilityGrant::ToolCall],
    );
    let grant = expect_ok(
        broker.check(&subject, &CapabilityRequest::ToolCall),
        "broker-mediated tool-call grant",
    );
    assert_eq!(grant, CapabilityGrant::ToolCall);
    assert!(
        direct_binding
            .direct_binding_slots()
            .iter()
            .all(|slot| slot.name() != grant.as_str()),
        "a broker tool-call grant must not become a direct purr-kit capability slot"
    );
}
