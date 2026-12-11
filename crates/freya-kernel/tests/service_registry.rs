//! Behavioural tests for the typed, scoped service registry.

use std::any::type_name;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use freya_kernel::{
    KernelError, KernelErrorCode, Scope, ScopeVisibility, ServiceHandle, ServiceKey,
};

#[derive(Debug, PartialEq, Eq)]
struct Primary(u32);

#[derive(Debug, PartialEq, Eq)]
struct Secondary(&'static str);

trait Greeter: Send + Sync {
    fn greet(&self) -> &'static str;
}

struct English;

impl Greeter for English {
    fn greet(&self) -> &'static str {
        "hello"
    }
}

const PRIMARY: ServiceKey<Primary> = ServiceKey::new("test.service");
const SECONDARY: ServiceKey<Secondary> = ServiceKey::new("test.service");
const PARENT: ServiceKey<Primary> = ServiceKey::new("parent.service");
const CHILD: ServiceKey<Primary> = ServiceKey::new("child.service");
const SIBLING: ServiceKey<Primary> = ServiceKey::new("sibling.service");
const SHARED: ServiceKey<Primary> = ServiceKey::new("shared.service");
const SHARED_SECONDARY: ServiceKey<Secondary> = ServiceKey::new("shared.service");
const HIDDEN: ServiceKey<Secondary> = ServiceKey::new("hidden.service");
const SOURCE: ServiceKey<Primary> = ServiceKey::new("source.service");
const UNREGISTERED: ServiceKey<Primary> = ServiceKey::new("unregistered.service");
const COUNTER: ServiceKey<AtomicUsize> = ServiceKey::new("counter.service");
const GREETER: ServiceKey<dyn Greeter> = ServiceKey::new("greeter.service");
const GREETER_TEXT: ServiceKey<String> = ServiceKey::new("greeter.service");

fn expect_ok<T>(result: Result<T, KernelError>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("expected success, got {error}"),
    }
}

fn expect_err<T>(result: Result<T, KernelError>) -> KernelError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected an error, got a successful result"),
    }
}

fn assert_code<T>(result: Result<T, KernelError>, expected: KernelErrorCode) -> KernelError {
    let error = expect_err(result);
    assert_eq!(error.code(), expected, "unexpected error: {error}");
    error
}

#[test]
fn error_codes_have_stable_spellings() {
    assert_eq!(
        KernelErrorCode::ServiceNotFound.as_str(),
        "SERVICE_NOT_FOUND"
    );
    assert_eq!(
        KernelErrorCode::ServiceTypeMismatch.as_str(),
        "SERVICE_TYPE_MISMATCH"
    );
    assert_eq!(
        KernelErrorCode::ServiceOutsideScope.as_str(),
        "SERVICE_OUTSIDE_SCOPE"
    );
    assert_eq!(
        KernelErrorCode::DuplicateService.as_str(),
        "DUPLICATE_SERVICE"
    );
    assert_eq!(KernelErrorCode::ScopeClosed.as_str(), "SCOPE_CLOSED");
    assert_eq!(KernelErrorCode::ScopeNotFound.as_str(), "SCOPE_NOT_FOUND");
    assert_eq!(
        KernelErrorCode::InternalStateError.as_str(),
        "INTERNAL_STATE_ERROR"
    );
}

#[test]
fn identifiers_have_stable_prefixed_display_forms() {
    let root = Scope::new_root();
    let handle = expect_ok(root.register(PRIMARY, Arc::new(Primary(1))));

    assert!(root.id().to_string().starts_with("scope:"));
    assert!(handle.id().to_string().starts_with("service:"));
    assert!(handle.generation().to_string().starts_with("generation:"));
    assert_eq!(handle.scope_id(), root.id());
    assert_eq!(handle.name(), PRIMARY.name());
}

#[test]
fn same_name_with_a_different_type_reports_the_name_and_both_types() {
    let root = Scope::new_root();
    let _registered = expect_ok(root.register(PRIMARY, Arc::new(Primary(1))));

    let error = assert_code(
        root.resolve(SECONDARY),
        KernelErrorCode::ServiceTypeMismatch,
    );

    match &error {
        KernelError::ServiceTypeMismatch {
            service,
            expected,
            actual,
            scope,
        } => {
            assert_eq!(service.as_str(), PRIMARY.name());
            assert_eq!(*expected, type_name::<Secondary>());
            assert_eq!(*actual, type_name::<Primary>());
            assert_eq!(*scope, root.id());
        }
        other => panic!("expected a type mismatch, got {other}"),
    }

    let message = error.to_string();
    assert!(message.contains("SERVICE_TYPE_MISMATCH"));
    assert!(message.contains(PRIMARY.name()));
    assert!(message.contains(type_name::<Primary>()));
    assert!(message.contains(type_name::<Secondary>()));
}

#[test]
fn unsized_trait_services_are_type_safe() {
    let root = Scope::new_root();
    let _registered = expect_ok(root.register(GREETER, Arc::new(English)));

    assert_eq!(expect_ok(root.resolve(GREETER)).greet(), "hello");

    let error = assert_code(
        root.resolve(GREETER_TEXT),
        KernelErrorCode::ServiceTypeMismatch,
    );
    assert!(error.to_string().contains(type_name::<dyn Greeter>()));
    assert!(error.to_string().contains(type_name::<String>()));
}

#[test]
fn duplicate_registration_is_rejected_and_replacement_switches_new_resolutions() {
    let root = Scope::new_root();
    let old = expect_ok(root.register(PRIMARY, Arc::new(Primary(1))));

    let duplicate = assert_code(
        root.register(PRIMARY, Arc::new(Primary(2))),
        KernelErrorCode::DuplicateService,
    );
    assert!(duplicate.to_string().contains("DUPLICATE_SERVICE"));
    assert_eq!(expect_ok(root.resolve(PRIMARY)).value().0, 1);

    let replacement = expect_ok(root.replace(PRIMARY, Arc::new(Primary(3))));
    assert_eq!(replacement.value().0, 3);
    assert_eq!(old.value().0, 1);
    assert_ne!(old.id(), replacement.id());
    assert!(replacement.generation() > old.generation());
    assert_eq!(expect_ok(root.resolve(PRIMARY)).value().0, 3);

    let mismatch = assert_code(
        root.replace(SECONDARY, Arc::new(Secondary("wrong type"))),
        KernelErrorCode::ServiceTypeMismatch,
    );
    assert!(mismatch.to_string().contains(type_name::<Primary>()));
    assert!(mismatch.to_string().contains(type_name::<Secondary>()));
    assert_eq!(expect_ok(root.resolve(PRIMARY)).value().0, 3);

    assert_code(
        root.register(SECONDARY, Arc::new(Secondary("duplicate name"))),
        KernelErrorCode::DuplicateService,
    );
}

#[test]
fn unregistration_revokes_future_resolution_but_not_issued_handles() {
    let root = Scope::new_root();
    let issued = expect_ok(root.register(PRIMARY, Arc::new(Primary(7))));

    expect_ok(root.unregister(PRIMARY));

    assert_code(root.resolve(PRIMARY), KernelErrorCode::ServiceNotFound);
    assert_eq!(issued.value().0, 7);
    assert_code(root.unregister(PRIMARY), KernelErrorCode::ServiceNotFound);
}

#[test]
fn children_see_parent_services_while_siblings_are_isolated() {
    let root = Scope::new_root();
    let parent = expect_ok(root.create_child(ScopeVisibility::Inherit));
    let left = expect_ok(parent.create_child(ScopeVisibility::Inherit));
    let right = expect_ok(parent.create_child(ScopeVisibility::Inherit));

    let _root_service = expect_ok(root.register(PARENT, Arc::new(Primary(10))));
    assert_eq!(expect_ok(left.resolve(PARENT)).value().0, 10);
    assert_eq!(expect_ok(right.resolve(PARENT)).value().0, 10);
    assert_code(
        left.register(PARENT, Arc::new(Primary(11))),
        KernelErrorCode::DuplicateService,
    );

    let _left_service = expect_ok(left.register(SIBLING, Arc::new(Primary(20))));
    let outside = assert_code(right.resolve(SIBLING), KernelErrorCode::ServiceOutsideScope);
    match &outside {
        KernelError::ServiceOutsideScope {
            service,
            requested_in,
            registered_in,
        } => {
            assert_eq!(service.as_str(), SIBLING.name());
            assert_eq!(*requested_in, right.id());
            assert_eq!(*registered_in, left.id());
        }
        other => panic!("expected an outside-scope error, got {other}"),
    }

    assert_code(root.resolve(SIBLING), KernelErrorCode::ServiceOutsideScope);
    assert_code(
        right.resolve(UNREGISTERED),
        KernelErrorCode::ServiceNotFound,
    );

    let _left_shared = expect_ok(left.register(SHARED, Arc::new(Primary(21))));
    let right_shared = expect_ok(right.register(SHARED, Arc::new(Primary(22))));
    assert_eq!(expect_ok(left.resolve(SHARED)).value().0, 21);
    assert_eq!(right_shared.value().0, 22);
    assert_eq!(expect_ok(right.resolve(SHARED)).value().0, 22);
}

#[test]
fn isolated_scope_sees_only_explicitly_bridged_services() {
    let root = Scope::new_root();
    let _shared = expect_ok(root.register(SHARED, Arc::new(Primary(1))));
    let _hidden = expect_ok(root.register(HIDDEN, Arc::new(Secondary("hidden"))));
    let isolated = expect_ok(root.create_child(ScopeVisibility::Isolated));

    assert_code(
        isolated.resolve(SHARED),
        KernelErrorCode::ServiceOutsideScope,
    );
    assert_code(
        isolated.resolve(HIDDEN),
        KernelErrorCode::ServiceOutsideScope,
    );

    expect_ok(isolated.bridge(&root, SHARED));
    assert_eq!(expect_ok(isolated.resolve(SHARED)).value().0, 1);
    assert_code(
        isolated.resolve(HIDDEN),
        KernelErrorCode::ServiceOutsideScope,
    );
    assert_code(
        isolated.bridge(&root, SHARED),
        KernelErrorCode::DuplicateService,
    );

    let mismatch = assert_code(
        isolated.resolve(SHARED_SECONDARY),
        KernelErrorCode::ServiceTypeMismatch,
    );
    assert!(mismatch.to_string().contains(type_name::<Primary>()));
    assert!(mismatch.to_string().contains(type_name::<Secondary>()));

    expect_ok(root.replace(SHARED, Arc::new(Primary(2))));
    assert_eq!(expect_ok(isolated.resolve(SHARED)).value().0, 2);

    let source = expect_ok(root.create_child(ScopeVisibility::Inherit));
    let _source_service = expect_ok(source.register(SOURCE, Arc::new(Primary(9))));
    let bridged_from_sibling = expect_ok(root.create_child(ScopeVisibility::Isolated));
    expect_ok(bridged_from_sibling.bridge(&source, SOURCE));
    assert_eq!(expect_ok(bridged_from_sibling.resolve(SOURCE)).value().0, 9);

    source.close();
    assert_code(
        bridged_from_sibling.resolve(SOURCE),
        KernelErrorCode::ServiceNotFound,
    );
    assert!(!bridged_from_sibling.is_closed());

    let local_replacement = expect_ok(bridged_from_sibling.register(SOURCE, Arc::new(Primary(11))));
    assert_eq!(local_replacement.value().0, 11);
    assert_eq!(
        expect_ok(bridged_from_sibling.resolve(SOURCE)).value().0,
        11
    );
}

#[test]
fn closing_a_scope_cascades_to_children_and_revokes_services() {
    let root = Scope::new_root();
    let sibling = expect_ok(root.create_child(ScopeVisibility::Inherit));
    let parent = expect_ok(root.create_child(ScopeVisibility::Inherit));
    let child = expect_ok(parent.create_child(ScopeVisibility::Inherit));

    let parent_service = expect_ok(parent.register(PARENT, Arc::new(Primary(30))));
    let child_service = expect_ok(child.register(CHILD, Arc::new(Primary(31))));
    let _sibling_service = expect_ok(sibling.register(SIBLING, Arc::new(Primary(32))));

    parent.close();

    assert!(parent.is_closed());
    assert!(child.is_closed());
    assert!(!root.is_closed());
    assert!(!sibling.is_closed());

    assert_code(parent.resolve(PARENT), KernelErrorCode::ScopeClosed);
    assert_code(child.resolve(CHILD), KernelErrorCode::ScopeClosed);
    assert_code(
        child.register(CHILD, Arc::new(Primary(33))),
        KernelErrorCode::ScopeClosed,
    );
    assert_code(
        child.create_child(ScopeVisibility::Inherit),
        KernelErrorCode::ScopeClosed,
    );
    assert_code(root.find_scope(parent.id()), KernelErrorCode::ScopeNotFound);
    assert_code(root.find_scope(child.id()), KernelErrorCode::ScopeNotFound);

    assert_eq!(parent_service.value().0, 30);
    assert_eq!(child_service.value().0, 31);
    assert_eq!(expect_ok(sibling.resolve(SIBLING)).value().0, 32);

    parent.close();
    assert!(parent.is_closed());
}

#[test]
fn scope_ids_from_another_tree_are_not_found() {
    let first = Scope::new_root();
    let second = Scope::new_root();

    assert_code(
        first.find_scope(second.id()),
        KernelErrorCode::ScopeNotFound,
    );
    assert_eq!(expect_ok(first.find_scope(first.id())).id(), first.id());
}

#[test]
fn concurrent_resolutions_share_the_service_without_panicking() {
    let root = Scope::new_root();
    let counter = Arc::new(AtomicUsize::new(0));
    let _handle = expect_ok(root.register(COUNTER, Arc::clone(&counter)));

    let mut workers = Vec::new();
    for _ in 0..8 {
        let scope = root.clone();
        workers.push(thread::spawn(move || {
            for _ in 0..2_000 {
                let handle: ServiceHandle<AtomicUsize> = match scope.resolve(COUNTER) {
                    Ok(handle) => handle,
                    Err(error) => panic!("concurrent resolve failed: {error}"),
                };
                handle.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for worker in workers {
        if let Err(payload) = worker.join() {
            std::panic::resume_unwind(payload);
        }
    }

    assert_eq!(counter.load(Ordering::Relaxed), 16_000);
}

#[test]
fn a_parent_scope_does_not_accumulate_dropped_child_references() {
    let root = Scope::new_root();

    for _ in 0..512 {
        let child = expect_ok(root.create_child(ScopeVisibility::Inherit));
        let _service = expect_ok(child.register(CHILD, Arc::new(Primary(1))));
        drop(child);
    }

    assert_eq!(
        root.live_child_count(),
        0,
        "dropped child scopes must not remain live in the parent"
    );

    let live = expect_ok(root.create_child(ScopeVisibility::Inherit));
    assert_eq!(root.live_child_count(), 1);
    let _live_service = expect_ok(live.register(CHILD, Arc::new(Primary(2))));
    drop(live);
    assert_eq!(root.live_child_count(), 0);
}
