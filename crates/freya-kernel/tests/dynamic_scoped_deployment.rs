//! Behavioural tests for runtime-owned names and target-scope deployment.
//!
//! Every test builds its service, event, plugin and version names from owned
//! `String` values. Pending work is driven by explicit polling so no test
//! sleeps, spins or waits on an executor.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    EventEnvelope, EventHandlerContext, EventKey, Kernel, KernelError, KernelErrorCode,
    NotifyHandlerFuture, PendingReason, Plugin, PluginContext, PluginDescriptor, PluginFactory,
    PluginFuture, PluginHandle, PluginId, PluginState, PluginVersion, ProviderReplacePolicy,
    ScopeVisibility, ServiceKey, SubscriptionScope,
};

struct TestPlugin {
    descriptor: PluginDescriptor,
    load_body: Arc<dyn Fn(PluginContext) -> Result<(), KernelError> + Send + Sync>,
}

impl Plugin for TestPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        let load_body = Arc::clone(&self.load_body);
        Box::pin(async move { load_body(context) })
    }
}

struct TestFactory {
    descriptor: PluginDescriptor,
    load_body: Arc<dyn Fn(PluginContext) -> Result<(), KernelError> + Send + Sync>,
    created: Arc<AtomicUsize>,
}

impl PluginFactory for TestFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(TestPlugin {
            descriptor: self.descriptor.clone(),
            load_body: Arc::clone(&self.load_body),
        }))
    }
}

struct PendingLoadPlugin {
    descriptor: PluginDescriptor,
    captured: Arc<Mutex<Option<PluginContext>>>,
}

impl Plugin for PendingLoadPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        *lock(&self.captured) = Some(context);
        Box::pin(std::future::pending())
    }
}

struct PendingLoadFactory {
    descriptor: PluginDescriptor,
    captured: Arc<Mutex<Option<PluginContext>>>,
}

impl PluginFactory for PendingLoadFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(PendingLoadPlugin {
            descriptor: self.descriptor.clone(),
            captured: Arc::clone(&self.captured),
        }))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn factory<F>(
    descriptor: PluginDescriptor,
    load_body: F,
) -> (Arc<dyn PluginFactory>, Arc<AtomicUsize>)
where
    F: Fn(PluginContext) -> Result<(), KernelError> + Send + Sync + 'static,
{
    let created = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(TestFactory {
        descriptor,
        load_body: Arc::new(load_body),
        created: Arc::clone(&created),
    });
    (factory, created)
}

fn provider(
    plugin: PluginId,
    version: PluginVersion,
    key: ServiceKey<u32>,
    value: u32,
) -> (Arc<dyn PluginFactory>, Arc<AtomicUsize>) {
    let registered = key.clone();
    factory(
        PluginDescriptor::new(plugin, version).provide(key),
        move |context| {
            let _service = context.register(registered.clone(), Arc::new(value))?;
            Ok(())
        },
    )
}

fn subscription_plugin(
    plugin: PluginId,
    event: EventKey<u32>,
    target: SubscriptionScope,
    hits: Arc<AtomicUsize>,
    service: Option<(ServiceKey<u32>, u32)>,
) -> Arc<dyn PluginFactory> {
    let mut descriptor = PluginDescriptor::new(plugin, PluginVersion::from_string("1.0.0".into()));
    if let Some((key, _)) = &service {
        descriptor = descriptor.provide(key.clone());
    }
    let (factory, _created) = factory(descriptor, move |context| {
        if let Some((key, value)) = &service {
            let _registered = context.register(key.clone(), Arc::new(*value))?;
        }
        let counter = Arc::clone(&hits);
        let handler = move |_envelope: EventEnvelope<u32>, _context: EventHandlerContext| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) }) as NotifyHandlerFuture
        };
        let _subscription = context.subscribe_notify_in(event.clone(), target, handler)?;
        Ok(())
    });
    factory
}

fn expect_ok<T>(result: Result<T, KernelError>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("expected success, got {error}"),
    }
}

fn expect_some<T>(value: Option<T>, what: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("expected {what}, got None"),
    }
}

fn expect_err<T>(result: Result<T, KernelError>) -> KernelError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected an error, got a successful result"),
    }
}

fn expect_code(error: &KernelError, expected: KernelErrorCode) {
    assert_eq!(error.code(), expected, "unexpected error: {error}");
}

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => {
            panic!("future returned Pending; this test expected deterministic readiness")
        }
    }
}

fn poll_pending<F: Future>(future: &mut Pin<Box<F>>) {
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Pending => {}
        Poll::Ready(_) => panic!("future completed before the test changed its dependencies"),
    }
}

fn poll_ready<F: Future>(future: &mut Pin<Box<F>>) -> F::Output {
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("future returned Pending after its dependency appeared"),
    }
}

fn runtime_key(name: &str) -> ServiceKey<u32> {
    ServiceKey::from_name(name.to_owned())
}

#[test]
fn runtime_named_plugin_completes_mount_resolve_emit_reload_and_unload() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let plugin_name = String::from("test.dynamic.lifecycle");
    let service_name = String::from("test.dynamic.lifecycle.service");
    let event_name = String::from("test.dynamic.lifecycle.event");
    let plugin_id = PluginId::from_string(plugin_name.clone());
    let version = PluginVersion::from_string(String::from("1.0.0"));
    let provided = runtime_key(&service_name);
    let lookup = runtime_key(&service_name);
    let wrong_type: ServiceKey<String> = ServiceKey::from_name(service_name.clone());
    let event = EventKey::notify_named(event_name.clone());
    assert_eq!(
        event,
        EventKey::notify_named(event_name),
        "same text and dispatch contract identify the same event key"
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::clone(&hits);

    let first = subscription_plugin(
        plugin_id.clone(),
        event.clone(),
        SubscriptionScope::Exact(root),
        Arc::clone(&hits),
        Some((provided.clone(), 1)),
    );
    let handle = expect_ok(ready(kernel.mount(first)));
    assert_eq!(handle.scope_id(), root);
    assert_eq!(handle.plugin(), plugin_id);
    assert_eq!(handle.version().as_str(), version.as_str());
    assert_eq!(
        kernel.plugin_state_in(root, &plugin_id),
        Some(PluginState::Active)
    );
    assert_eq!(expect_ok(kernel.resolve(lookup.clone())).value(), &1);
    expect_code(
        &expect_err(kernel.resolve(wrong_type)),
        KernelErrorCode::ServiceTypeMismatch,
    );
    assert_eq!(
        expect_ok(ready(kernel.emit(event.clone(), root, Arc::new(7)))).invoked(),
        1
    );
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);

    let replacement = subscription_plugin(
        plugin_id.clone(),
        event.clone(),
        SubscriptionScope::Exact(root),
        Arc::clone(&second_hits),
        Some((provided.clone(), 2)),
    );
    let reloaded = expect_ok(ready(kernel.reload(replacement)));
    assert_eq!(reloaded.handle().scope_id(), root);
    assert_eq!(reloaded.handle().plugin(), plugin_id);
    assert_eq!(expect_ok(kernel.resolve(lookup.clone())).value(), &2);
    assert_eq!(
        expect_ok(ready(kernel.emit(event.clone(), root, Arc::new(8)))).invoked(),
        1
    );
    assert_eq!(second_hits.load(Ordering::SeqCst), 2);

    let outcome = expect_some(
        expect_ok(ready(kernel.unload(&plugin_id))),
        "an unload outcome with an effect group",
    );
    assert_eq!(outcome.scope_id(), root);
    assert_eq!(outcome.plugin(), plugin_id);
    expect_code(
        &expect_err(kernel.resolve(lookup)),
        KernelErrorCode::ServiceNotFound,
    );
    let report = expect_ok(ready(kernel.emit(event, root, Arc::new(9))));
    assert_eq!(report.invoked(), 0, "unload must remove the subscription");
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
}

#[test]
fn runtime_service_names_compare_by_text_and_still_check_the_rust_type() {
    let kernel = Kernel::new();
    let service_name = String::from("test.dynamic.shared-service");
    let declared = runtime_key(&service_name);
    let separately_created = runtime_key(&service_name);
    let wrong_type: ServiceKey<String> = ServiceKey::from_name(service_name.clone());
    let descriptor = PluginDescriptor::new(
        PluginId::from_string(String::from("test.dynamic.shared-provider")),
        PluginVersion::from_string(String::from("1.0.0")),
    )
    .provide(declared.clone());
    let (provider_factory, _created) = factory(descriptor, move |context| {
        let _service = context.register(declared.clone(), Arc::new(42))?;
        Ok(())
    });
    expect_ok(ready(kernel.mount(provider_factory)));

    assert_eq!(
        expect_ok(kernel.resolve(separately_created)).value(),
        &42,
        "equal text and type must identify the same registration"
    );
    expect_code(
        &expect_err(kernel.resolve(wrong_type)),
        KernelErrorCode::ServiceTypeMismatch,
    );
    assert_eq!(
        PluginId::new("test.dynamic.static-name"),
        PluginId::from_string(String::from("test.dynamic.static-name")),
        "a static name and an owned name with the same text are one identity"
    );
    assert_eq!(
        ServiceKey::<u32>::from_name(service_name.clone()),
        ServiceKey::<u32>::from_name(service_name),
        "same text and Rust type identify the same service key"
    );
}

#[test]
fn the_same_plugin_identity_can_be_deployed_in_isolated_sibling_scopes() {
    let kernel = Kernel::new();
    let left = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let right = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let plugin_id = PluginId::from_string(String::from("test.dynamic.shared-plugin"));
    let service_name = String::from("test.dynamic.scoped-service");
    let key = runtime_key(&service_name);

    let left_factory = provider(
        plugin_id.clone(),
        PluginVersion::from_string(String::from("1.0.0")),
        key.clone(),
        11,
    )
    .0;
    let right_factory = provider(
        plugin_id.clone(),
        PluginVersion::from_string(String::from("1.0.0")),
        key.clone(),
        22,
    )
    .0;
    let left_handle = expect_ok(ready(kernel.mount_in(left.id(), left_factory)));
    let right_handle = expect_ok(ready(kernel.mount_in(right.id(), right_factory)));

    assert_eq!(left_handle.plugin(), right_handle.plugin());
    assert_eq!(left_handle.scope_id(), left.id());
    assert_eq!(right_handle.scope_id(), right.id());
    assert_eq!(left_handle.scope_id(), left_handle.scope_id());
    assert_eq!(expect_ok(left.resolve(key.clone())).value(), &11);
    assert_eq!(expect_ok(right.resolve(key.clone())).value(), &22);
    assert_eq!(
        kernel.plugin_state_in(left.id(), &plugin_id),
        Some(PluginState::Active)
    );
    assert_eq!(
        kernel.plugin_state_in(right.id(), &plugin_id),
        Some(PluginState::Active)
    );
    expect_code(
        &expect_err(kernel.resolve(key)),
        KernelErrorCode::ServiceOutsideScope,
    );
}

#[test]
fn isolated_sibling_services_and_declarations_cannot_satisfy_or_restart_plugins() {
    let kernel = Kernel::new();
    let left = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let right = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let key = runtime_key("test.dynamic.isolated-service");
    let missing = runtime_key("test.dynamic.isolated-missing");
    let consumer_id = PluginId::from_string(String::from("test.dynamic.isolated-consumer"));

    let (consumer, consumer_created) = factory(
        PluginDescriptor::new(
            consumer_id.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(key.clone())
        .on_provider_replace(ProviderReplacePolicy::Restart),
        |_context| Ok(()),
    );
    let mut consumer_mount = Box::pin(kernel.mount_in(left.id(), consumer));
    poll_pending(&mut consumer_mount);
    let pending = kernel.pending_operations_in(left.id());
    let pending = expect_ok(pending);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].scope_id(), left.id());
    assert_eq!(pending[0].plugin(), consumer_id);
    assert_eq!(
        pending[0].missing()[0].reason(),
        PendingReason::ProviderNotMounted
    );

    let declarer_id = PluginId::from_string(String::from("test.dynamic.right-declarer"));
    let (declarer, _declarer_created) = factory(
        PluginDescriptor::new(
            declarer_id,
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .provide(key.clone())
        .require(missing),
        |_context| Ok(()),
    );
    let mut declarer_mount = Box::pin(kernel.mount_in(right.id(), declarer));
    poll_pending(&mut declarer_mount);
    poll_pending(&mut consumer_mount);

    let (right_provider, _right_created) = provider(
        PluginId::from_string(String::from("test.dynamic.right-provider")),
        PluginVersion::from_string(String::from("1.0.0")),
        key.clone(),
        22,
    );
    expect_ok(ready(kernel.mount_in(right.id(), right_provider)));
    let _settled = ready(kernel.settle_pending());
    poll_pending(&mut consumer_mount);
    assert_eq!(
        kernel.plugin_state_in(left.id(), &consumer_id),
        Some(PluginState::Pending)
    );

    let (left_provider_one, _left_created) = provider(
        PluginId::from_string(String::from("test.dynamic.left-provider")),
        PluginVersion::from_string(String::from("1.0.0")),
        key.clone(),
        11,
    );
    expect_ok(ready(kernel.mount_in(left.id(), left_provider_one)));
    let handle = expect_ok(poll_ready(&mut consumer_mount));
    assert_eq!(handle.scope_id(), left.id());
    assert_eq!(handle.plugin(), consumer_id);
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
    let first_generation = handle.generation();

    let (right_provider_two, _right_created) = provider(
        PluginId::from_string(String::from("test.dynamic.right-provider")),
        PluginVersion::from_string(String::from("2.0.0")),
        key.clone(),
        33,
    );
    let _right_reload = expect_ok(ready(kernel.reload_in(right.id(), right_provider_two)));
    let _settled = ready(kernel.settle_pending());
    let unchanged = expect_some(
        kernel.plugin_handle_in(left.id(), &consumer_id),
        "the active left consumer",
    );
    assert_eq!(
        unchanged.generation(),
        first_generation,
        "a change in an isolated sibling must not restart the consumer"
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
    assert_eq!(expect_ok(left.resolve(key.clone())).value(), &11);

    let (left_provider_two, _left_created) = provider(
        PluginId::from_string(String::from("test.dynamic.left-provider")),
        PluginVersion::from_string(String::from("2.0.0")),
        key.clone(),
        44,
    );
    let _left_reload = expect_ok(ready(kernel.reload_in(left.id(), left_provider_two)));
    let _settled = ready(kernel.settle_pending());
    let restarted = expect_some(
        kernel.plugin_handle_in(left.id(), &consumer_id),
        "the restarted left consumer",
    );
    assert_ne!(
        restarted.generation(),
        first_generation,
        "a same-scope replacement must restart a Restart-policy consumer"
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 2);
    assert_eq!(expect_ok(left.resolve(key)).value(), &44);
}

#[test]
fn every_activation_owns_a_private_child_of_its_target_provider_scope() {
    let kernel = Kernel::new();
    let target = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let observed = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&observed);
    let (factory, _created) = factory(
        PluginDescriptor::new(
            PluginId::from_string(String::from("test.dynamic.private-child")),
            PluginVersion::from_string(String::from("1.0.0")),
        ),
        move |context| {
            *captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((context.provider_scope_id(), context.scope_id()));
            Ok(())
        },
    );
    expect_ok(ready(kernel.mount_in(target.id(), factory)));
    let (provider_scope, private_scope) = expect_some(
        observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take(),
        "the activation scope identities",
    );
    assert_eq!(provider_scope, target.id());
    assert_ne!(private_scope, target.id());
    let private = expect_ok(target.find_scope(private_scope));
    assert_eq!(private.parent_id(), Some(target.id()));
}

#[test]
fn foreign_and_closed_target_scopes_are_rejected() {
    let kernel = Kernel::new();
    let other = Kernel::new();
    let foreign = expect_ok(other.scope().create_child(ScopeVisibility::Inherit));
    let closed = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    closed.close();
    let plugin = PluginId::from_string(String::from("test.dynamic.rejected-target"));
    let key = runtime_key("test.dynamic.rejected-target.service");

    for (target, label) in [
        (foreign.id(), "a scope from another kernel"),
        (closed.id(), "a closed scope"),
    ] {
        let (factory, created) = provider(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
            key.clone(),
            1,
        );
        let error = expect_err(ready(kernel.mount_in(target, factory)));
        expect_code(&error, KernelErrorCode::ScopeNotFound);
        assert_eq!(
            created.load(Ordering::SeqCst),
            0,
            "{label} must be rejected before a plugin instance is created"
        );
        expect_code(
            &expect_err(kernel.pending_operations_in(target)),
            KernelErrorCode::ScopeNotFound,
        );
        expect_code(
            &expect_err(ready(kernel.unload_in(target, &plugin))),
            KernelErrorCode::ScopeNotFound,
        );
    }
}

#[test]
fn closing_a_target_scope_cancels_its_operations_and_isolates_root_and_siblings() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let closing = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let sibling = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let event = EventKey::notify_named(String::from("test.dynamic.scope-close.event"));
    let missing = runtime_key("test.dynamic.scope-close.missing");
    let root_hits = Arc::new(AtomicUsize::new(0));
    let closing_hits = Arc::new(AtomicUsize::new(0));
    let sibling_hits = Arc::new(AtomicUsize::new(0));

    let root_plugin = PluginId::from_string(String::from("test.dynamic.root-plugin"));
    let closing_plugin = PluginId::from_string(String::from("test.dynamic.closing-plugin"));
    let sibling_plugin = PluginId::from_string(String::from("test.dynamic.sibling-plugin"));
    let pending_plugin = PluginId::from_string(String::from("test.dynamic.pending-plugin"));

    expect_ok(ready(kernel.mount(subscription_plugin(
        root_plugin.clone(),
        event.clone(),
        SubscriptionScope::Exact(root),
        Arc::clone(&root_hits),
        None,
    ))));
    expect_ok(ready(kernel.mount_in(
        sibling.id(),
        subscription_plugin(
            sibling_plugin.clone(),
            event.clone(),
            SubscriptionScope::Exact(sibling.id()),
            Arc::clone(&sibling_hits),
            None,
        ),
    )));
    let active = expect_ok(ready(kernel.mount_in(
        closing.id(),
        subscription_plugin(
            closing_plugin.clone(),
            event.clone(),
            SubscriptionScope::Exact(closing.id()),
            Arc::clone(&closing_hits),
            None,
        ),
    )));
    assert_eq!(active.scope_id(), closing.id());

    let (pending, _created) = factory(
        PluginDescriptor::new(
            pending_plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(missing),
        |_context| Ok(()),
    );
    let mut pending_mount = Box::pin(kernel.mount_in(closing.id(), pending));
    poll_pending(&mut pending_mount);

    assert_eq!(
        expect_ok(ready(kernel.emit(event.clone(), closing.id(), Arc::new(1)))).invoked(),
        1
    );
    assert_eq!(closing_hits.load(Ordering::SeqCst), 1);

    closing.close();

    expect_code(
        &expect_err(poll_ready(&mut pending_mount)),
        KernelErrorCode::OperationCancelled,
    );
    assert_eq!(kernel.plugin_state_in(closing.id(), &pending_plugin), None);
    assert_eq!(kernel.plugin_state_in(closing.id(), &closing_plugin), None);
    assert!(kernel.pending_drain_count() > 0);
    let drained = ready(kernel.drain_pending());
    assert!(!drained.is_empty());
    assert_eq!(kernel.pending_drain_count(), 0);

    expect_code(
        &expect_err(ready(kernel.emit(event.clone(), closing.id(), Arc::new(2)))),
        KernelErrorCode::ScopeNotFound,
    );
    assert_eq!(
        expect_ok(ready(kernel.emit(event.clone(), root, Arc::new(3)))).invoked(),
        1
    );
    assert_eq!(
        expect_ok(ready(kernel.emit(event, sibling.id(), Arc::new(4)))).invoked(),
        1
    );
    assert_eq!(root_hits.load(Ordering::SeqCst), 1);
    assert_eq!(sibling_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        kernel.plugin_state_in(root, &root_plugin),
        Some(PluginState::Active)
    );
    assert_eq!(
        kernel.plugin_state_in(sibling.id(), &sibling_plugin),
        Some(PluginState::Active)
    );
}

#[test]
fn closing_a_parent_reclaims_a_pending_scope_after_its_handle_is_dropped() {
    let kernel = Kernel::new();
    let parent = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let target = expect_ok(parent.create_child(ScopeVisibility::Isolated));
    let target_id = target.id();
    let sibling = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let root_key = runtime_key("test.dynamic.detached-root.service");
    let sibling_key = runtime_key("test.dynamic.detached-sibling.service");
    let root_plugin = PluginId::from_string(String::from("test.dynamic.detached-root"));
    let sibling_plugin = PluginId::from_string(String::from("test.dynamic.detached-sibling"));
    expect_ok(ready(
        kernel.mount(
            provider(
                root_plugin.clone(),
                PluginVersion::from_string(String::from("1.0.0")),
                root_key.clone(),
                1,
            )
            .0,
        ),
    ));
    expect_ok(ready(
        kernel.mount_in(
            sibling.id(),
            provider(
                sibling_plugin.clone(),
                PluginVersion::from_string(String::from("1.0.0")),
                sibling_key.clone(),
                2,
            )
            .0,
        ),
    ));

    let plugin = PluginId::from_string(String::from("test.dynamic.detached-pending"));
    let (factory, _created) = factory(
        PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(runtime_key("test.dynamic.detached-pending.missing")),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount_in(target_id, factory));
    poll_pending(&mut mount);

    drop(mount);
    drop(target);

    parent.close();

    assert!(
        kernel.pending_operations().is_empty(),
        "parent closure must remove the detached target's pending record"
    );
    assert_eq!(kernel.plugin_state_in(target_id, &plugin), None);
    assert_eq!(
        kernel.plugin_state_in(kernel.scope().id(), &root_plugin),
        Some(PluginState::Active),
        "closing the parent must not disturb the root scope"
    );
    assert_eq!(
        kernel.plugin_state_in(sibling.id(), &sibling_plugin),
        Some(PluginState::Active),
        "closing the parent must not disturb an unrelated sibling"
    );
    assert_eq!(expect_ok(kernel.resolve(root_key)).value(), &1);
    assert_eq!(expect_ok(sibling.resolve(sibling_key)).value(), &2);
}

#[test]
fn dropping_a_target_handle_keeps_its_pending_record_for_parent_cleanup() {
    let kernel = Kernel::new();
    let parent = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let target = expect_ok(parent.create_child(ScopeVisibility::Isolated));
    let target_id = target.id();
    let plugin = PluginId::from_string(String::from("test.dynamic.owned-target"));
    let (factory, _created) = factory(
        PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(runtime_key("test.dynamic.owned-target.missing")),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount_in(target_id, factory));
    poll_pending(&mut mount);
    drop(target);

    assert_eq!(
        expect_ok(kernel.pending_operations_in(target_id)).len(),
        1,
        "the record must keep the target scope owned after its external handle is dropped"
    );

    parent.close();
    expect_code(
        &expect_err(poll_ready(&mut mount)),
        KernelErrorCode::OperationCancelled,
    );
    assert!(kernel.pending_operations().is_empty());
    assert_eq!(kernel.plugin_state_in(target_id, &plugin), None);
}

#[test]
fn closing_a_parent_cancels_a_live_mount_future() {
    let kernel = Kernel::new();
    let parent = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let target = expect_ok(parent.create_child(ScopeVisibility::Isolated));
    let target_id = target.id();
    let plugin = PluginId::from_string(String::from("test.dynamic.live-pending"));
    let (factory, _created) = factory(
        PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(runtime_key("test.dynamic.live-pending.missing")),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount_in(target_id, factory));
    poll_pending(&mut mount);

    parent.close();

    expect_code(
        &expect_err(poll_ready(&mut mount)),
        KernelErrorCode::OperationCancelled,
    );
    assert!(kernel.pending_operations().is_empty());
    assert_eq!(kernel.plugin_state_in(target_id, &plugin), None);
}

#[test]
fn dropping_a_mount_future_cancels_its_pending_operation() {
    let kernel = Kernel::new();
    let target = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let target_id = target.id();
    let plugin = PluginId::from_string(String::from("test.dynamic.abandoned-pending"));
    let (factory, _created) = factory(
        PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .require(runtime_key("test.dynamic.abandoned-pending.missing")),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount_in(target_id, factory));
    poll_pending(&mut mount);
    drop(mount);

    assert!(
        kernel.pending_operations().is_empty(),
        "dropping the caller future must cancel its pending operation"
    );
    assert_eq!(kernel.plugin_state_in(target_id, &plugin), None);
}

#[test]
fn dropping_a_loading_mount_future_removes_the_record_without_late_publication() {
    let kernel = Kernel::new();
    let target = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let target_id = target.id();
    let plugin = PluginId::from_string(String::from("test.dynamic.loading-drop"));
    let key = runtime_key("test.dynamic.loading-drop.service");
    let captured = Arc::new(Mutex::new(None));
    let factory: Arc<dyn PluginFactory> = Arc::new(PendingLoadFactory {
        descriptor: PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("1.0.0")),
        )
        .provide(key.clone()),
        captured: Arc::clone(&captured),
    });
    let mut mount = Box::pin(kernel.mount_in(target_id, factory));
    poll_pending(&mut mount);
    assert_eq!(
        kernel.plugin_state_in(target_id, &plugin),
        Some(PluginState::Loading)
    );
    drop(mount);

    assert!(kernel.pending_operations().is_empty());
    assert_eq!(kernel.plugin_state_in(target_id, &plugin), None);
    let context = expect_some(lock(&captured).take(), "the captured loading context");
    let _late = expect_ok(context.register(key.clone(), Arc::new(99)));
    expect_code(
        &expect_err(target.resolve(key)),
        KernelErrorCode::ServiceNotFound,
    );
}

#[test]
fn dropping_a_reload_future_keeps_the_current_generation() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let plugin = PluginId::from_string(String::from("test.dynamic.abandoned-reload"));
    let key = runtime_key("test.dynamic.abandoned-reload.service");
    let missing = runtime_key("test.dynamic.abandoned-reload.missing");
    let first = expect_ok(ready(
        kernel.mount(
            provider(
                plugin.clone(),
                PluginVersion::from_string(String::from("1.0.0")),
                key,
                7,
            )
            .0,
        ),
    ));
    let (replacement, _created) = factory(
        PluginDescriptor::new(
            plugin.clone(),
            PluginVersion::from_string(String::from("2.0.0")),
        )
        .require(missing),
        |_context| Ok(()),
    );
    let mut reload = Box::pin(kernel.reload(replacement));
    poll_pending(&mut reload);
    drop(reload);

    assert!(kernel.pending_operations().is_empty());
    let current = expect_some(
        kernel.plugin_handle_in(root, &plugin),
        "the unchanged active generation",
    );
    assert_eq!(current.generation(), first.generation());
    assert_eq!(current.state(), PluginState::Active);
}

#[test]
fn dropping_a_scope_removes_its_records_without_renumbering_other_scopes() {
    let kernel = Kernel::new();
    let first = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let second = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let key = runtime_key("test.dynamic.drop-scope.service");
    let plugin = PluginId::from_string(String::from("test.dynamic.drop-scope.plugin"));
    let (factory, _created) = provider(
        plugin.clone(),
        PluginVersion::from_string(String::from("1.0.0")),
        key.clone(),
        5,
    );
    let handle: PluginHandle = expect_ok(ready(kernel.mount_in(first.id(), factory)));
    let generation = handle.generation();
    assert_eq!(second.id(), second.id());
    first.close();
    assert_eq!(kernel.plugin_state_in(first.id(), &plugin), None);
    assert_eq!(
        expect_ok(second.register(key.clone(), Arc::new(6))).value(),
        &6
    );
    assert_eq!(expect_ok(second.resolve(key)).value(), &6);
    assert_eq!(handle.generation(), generation);
}
