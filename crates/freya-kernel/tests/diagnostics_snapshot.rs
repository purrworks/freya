//! Behavioural tests for the unified kernel diagnostics snapshot.
//!
//! Every snapshot assertion is deterministic: a future is polled with a waker
//! that only counts wakes, and the test inspects kernel state at a point where
//! the operation is either waiting or blocked on a lease. Nothing sleeps or
//! polls in a loop.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    Cancellation, EffectGroupState, EventKey, Kernel, KernelError, KernelErrorCode, KernelSnapshot,
    OperationKind, PendingDrainOrigin, PendingReason, Plugin, PluginBlockReason, PluginContext,
    PluginDescriptor, PluginFactory, PluginFuture, PluginHandle, PluginId, PluginSnapshot,
    PluginState, PluginVersion, ProviderReplacePolicy, ProviderUnavailablePolicy,
    RequirementStatus, ScopeId, ScopeVisibility, ServiceKey, ShutdownStage, SubscriptionScope,
};

const PROVIDER: ServiceKey<u32> = ServiceKey::new("test.snapshot.provider");
const OTHER: ServiceKey<u32> = ServiceKey::new("test.snapshot.other");
const VALUE: ServiceKey<String> = ServiceKey::new("test.snapshot.value");
const SIGNAL: EventKey<u32> = EventKey::notify("test.snapshot.signal");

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

fn expect_some<'a, T>(value: Option<&'a T>, what: &str) -> &'a T {
    match value {
        Some(value) => value,
        None => panic!("expected {what}"),
    }
}

fn find_plugin<'a>(
    snapshot: &'a KernelSnapshot,
    scope: ScopeId,
    plugin: &str,
) -> &'a PluginSnapshot {
    match snapshot.plugin(scope, &PluginId::from_name(plugin)) {
        Some(plugin) => plugin,
        None => panic!("expected a snapshot for `{plugin}` in {scope}"),
    }
}

fn expect_absent(snapshot: &KernelSnapshot, scope: ScopeId, plugin: &str) {
    let found = snapshot.plugin(scope, &PluginId::from_name(plugin));
    assert!(found.is_none(), "expected no snapshot for `{plugin}`");
}

type LoadBody = dyn Fn(PluginContext) -> Result<(), KernelError> + Send + Sync;

struct TestPlugin {
    descriptor: PluginDescriptor,
    load_body: Arc<LoadBody>,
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

/// A plugin whose load future never completes, so a test can observe the
/// `LOADING` operation state before the candidate publishes.
struct PendingLoadPlugin {
    descriptor: PluginDescriptor,
}

impl Plugin for PendingLoadPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, _context: PluginContext) -> PluginFuture<'a> {
        Box::pin(std::future::pending())
    }
}

struct PendingLoadFactory {
    descriptor: PluginDescriptor,
}

impl PluginFactory for PendingLoadFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(PendingLoadPlugin {
            descriptor: self.descriptor.clone(),
        }))
    }
}

struct TestFactory {
    descriptor: PluginDescriptor,
    load_body: Arc<LoadBody>,
}

impl PluginFactory for TestFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(TestPlugin {
            descriptor: self.descriptor.clone(),
            load_body: Arc::clone(&self.load_body),
        }))
    }
}

fn descriptor(name: &'static str, version: &'static str) -> PluginDescriptor {
    PluginDescriptor::new(PluginId::new(name), PluginVersion::new(version))
}

fn factory<F>(descriptor: PluginDescriptor, load_body: F) -> Arc<dyn PluginFactory>
where
    F: Fn(PluginContext) -> Result<(), KernelError> + Send + Sync + 'static,
{
    Arc::new(TestFactory {
        descriptor,
        load_body: Arc::new(load_body),
    })
}

fn provider_factory(version: &'static str, value: &'static str) -> Arc<dyn PluginFactory> {
    factory(
        descriptor("test.snapshot.provider", version).provide(VALUE),
        move |context| {
            let _handle = context.register(VALUE, Arc::new(String::from(value)))?;
            Ok(())
        },
    )
}

fn poll_with<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker) -> Poll<F::Output> {
    let mut context = Context::from_waker(waker);
    future.as_mut().poll(&mut context)
}

fn poll_ready<F: Future>(future: &mut Pin<Box<F>>, what: &str) -> F::Output {
    match poll_with(future, Waker::noop()) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("{what} returned Pending; the test expected readiness"),
    }
}

fn poll_pending<F: Future>(future: &mut Pin<Box<F>>, what: &str) {
    assert!(
        matches!(poll_with(future, Waker::noop()), Poll::Pending),
        "{what} returned Ready; the test expected a pending operation"
    );
}

fn mount_provider(kernel: &Kernel, version: &'static str, value: &'static str) -> PluginHandle {
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider_factory(version, value))),
        "the provider mount",
    ))
}

#[test]
fn a_pending_mount_reports_its_missing_service_and_reason() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let dependent = factory(
        descriptor("test.snapshot.dependent", "1.0.0").require(PROVIDER),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount(dependent));
    poll_pending(&mut mount, "a mount missing its required service");

    let snapshot = kernel.snapshot();
    assert_eq!(snapshot.root_scope(), root);
    assert_eq!(snapshot.revision(), kernel.scope().revision());
    assert_eq!(snapshot.shutdown().stage(), ShutdownStage::Idle);
    assert!(snapshot.shutdown().accepting_operations());
    assert_eq!(snapshot.plugins().len(), 1);

    let plugin = find_plugin(&snapshot, root, "test.snapshot.dependent");
    assert_eq!(plugin.scope_id(), root);
    assert_eq!(plugin.state(), PluginState::Pending);
    assert_eq!(plugin.version().as_str(), "1.0.0");
    assert!(plugin.current().is_none());

    let operation = expect_some(plugin.operation(), "a pending mount operation");
    assert_eq!(operation.kind(), OperationKind::Mount);
    assert_eq!(operation.state(), PluginState::Pending);
    assert_eq!(operation.revision(), snapshot.revision());
    assert_eq!(operation.missing().len(), 1);
    assert_eq!(operation.missing()[0].service().name(), PROVIDER.name());
    assert_eq!(
        operation.missing()[0].reason(),
        PendingReason::ProviderNotMounted
    );

    match plugin.requirements() {
        [requirement] => {
            assert_eq!(requirement.declaration().name(), PROVIDER.name());
            assert_eq!(
                requirement.status(),
                &RequirementStatus::Missing {
                    reason: PendingReason::ProviderNotMounted
                }
            );
        }
        other => panic!("expected one requirement, got {other:?}"),
    }
    match plugin.blocked_on() {
        Some(PluginBlockReason::MissingServices {
            operation: id,
            missing,
        }) => {
            assert_eq!(*id, operation.operation());
            assert_eq!(*missing, 1);
        }
        other => panic!("expected a missing-service block reason, got {other:?}"),
    }

    let scope = expect_some(snapshot.scope(root), "the root scope");
    assert!(!scope.closed());
    assert_eq!(scope.parent(), None);
    assert!(scope.services().is_empty());
    assert!(snapshot.pending_drains().is_empty());
}

#[test]
fn a_replacement_snapshot_reports_the_new_generation_and_keeps_the_old_one_in_its_drain() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let first = mount_provider(&kernel, "1.0.0", "first");
    let first_generation = first.generation();
    let lease = expect_ok(kernel.resolve_leased(VALUE));
    let cancellation = Cancellation::new();
    cancellation.cancel();

    let replacement = factory(
        descriptor("test.snapshot.provider", "2.0.0")
            .provide(VALUE)
            .on_provider_replace(ProviderReplacePolicy::Restart)
            .on_provider_unavailable(ProviderUnavailablePolicy::Deactivate),
        |context| {
            let _handle = context.register(VALUE, Arc::new(String::from("second")))?;
            Ok(())
        },
    );
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.reload_with_cancellation(replacement, Some(&cancellation))),
        "a reload whose replaced generation cannot drain while a lease is held",
    ));
    assert_eq!(error.code(), KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled {
            generation,
            active_leases,
            ..
        } => {
            assert_eq!(*generation, first_generation);
            assert_eq!(*active_leases, 1);
        }
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }

    let snapshot = kernel.snapshot();
    let plugin = find_plugin(&snapshot, root, "test.snapshot.provider");
    assert_eq!(plugin.state(), PluginState::Active);
    assert!(plugin.operation().is_none());
    assert!(plugin.blocked_on().is_none());
    assert_eq!(plugin.replace_policy(), ProviderReplacePolicy::Restart);
    assert_eq!(
        plugin.unavailable_policy(),
        ProviderUnavailablePolicy::Deactivate
    );
    let current = expect_some(plugin.current(), "the replacement generation");
    assert_ne!(current.generation(), first_generation);
    assert_eq!(current.effect_state(), EffectGroupState::Active);

    let drain = match snapshot.pending_drains() {
        [drain] => drain,
        other => panic!("expected exactly one pending drain, got {other:?}"),
    };
    assert_eq!(drain.scope_id(), root);
    assert_eq!(drain.plugin(), plugin.plugin());
    assert_eq!(drain.generation(), first_generation);
    assert_eq!(drain.origin(), PendingDrainOrigin::Cancelled);
    assert!(drain.cancelled());
    assert_eq!(drain.effect_state(), EffectGroupState::Draining);
    assert_eq!(drain.active_leases(), 1);
    assert!(drain.pending_cleanups() >= 1);
    assert_ne!(drain.owner(), current.owner());

    let scope = expect_some(snapshot.scope(root), "the root scope");
    let service = expect_some(
        scope
            .services()
            .iter()
            .find(|service| service.name() == VALUE.name()),
        "the replacement service",
    );
    assert_eq!(service.generation(), current.generation());
    assert_eq!(service.owner(), current.owner());
    assert_eq!(service.active_leases(), 0);
    assert!(!service.retired());
    assert_eq!(service.type_name(), std::any::type_name::<String>());

    drop(lease);
    let reports = poll_ready(&mut Box::pin(kernel.drain_pending()), "the pending drain");
    assert_eq!(reports.len(), 1);
    let settled = kernel.snapshot();
    assert!(settled.pending_drains().is_empty());
    assert_eq!(
        snapshot.pending_drains().len(),
        1,
        "the earlier snapshot must not change when the kernel finishes the drain"
    );
}

#[test]
fn an_active_service_lease_explains_an_unload_drain_until_it_is_released() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let handle = mount_provider(&kernel, "1.0.0", "value");
    let lease = expect_ok(kernel.resolve_leased(VALUE));

    let before = kernel.snapshot();
    let scope = expect_some(before.scope(root), "the root scope");
    let service = expect_some(
        scope
            .services()
            .iter()
            .find(|service| service.name() == VALUE.name()),
        "the visible service",
    );
    assert_eq!(service.active_leases(), 1);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.unload_with_cancellation(handle.plugin(), Some(&cancellation))),
        "an unload whose drain is cancelled while a lease is held",
    ));
    assert_eq!(error.code(), KernelErrorCode::DrainCancelled);

    let snapshot = kernel.snapshot();
    let plugin = find_plugin(&snapshot, root, "test.snapshot.provider");
    assert_eq!(plugin.state(), PluginState::Unloading);
    assert!(plugin.current().is_none());
    assert!(plugin.operation().is_none());
    assert_eq!(plugin.blocked_on(), Some(&PluginBlockReason::EffectDrain));

    let drain = match snapshot.pending_drains() {
        [drain] => drain,
        other => panic!("expected exactly one pending drain, got {other:?}"),
    };
    assert_eq!(drain.generation(), handle.generation());
    assert_eq!(drain.active_leases(), 1);
    assert_eq!(drain.pending_cleanups(), 1);
    assert!(drain.cancelled());
    assert!(
        snapshot
            .scope(root)
            .map(|scope| scope.services().is_empty())
            .unwrap_or(false),
        "a revoked service must not stay visible in the snapshot"
    );

    drop(lease);
    let reports = poll_ready(&mut Box::pin(kernel.drain_pending()), "the pending unload");
    assert_eq!(reports.len(), 1);
    let settled = kernel.snapshot();
    assert!(settled.plugins().is_empty());
    assert!(settled.pending_drains().is_empty());
    expect_absent(&settled, root, "test.snapshot.provider");
}

#[test]
fn scope_isolation_keeps_services_and_pending_reasons_apart() {
    let kernel = Kernel::new();
    let scope_a = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let scope_b = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));

    let dependent = factory(
        descriptor("test.snapshot.b-dependent", "1.0.0").require(PROVIDER),
        |_context| Ok(()),
    );
    let mut dependent_mount = Box::pin(kernel.mount_in(scope_b.id(), dependent));
    poll_pending(
        &mut dependent_mount,
        "a mount missing a service nowhere mounted",
    );

    let provider = factory(
        descriptor("test.snapshot.a-provider", "1.0.0")
            .provide(PROVIDER)
            .require(OTHER),
        |context| {
            let _handle = context.register(PROVIDER, Arc::new(7u32))?;
            Ok(())
        },
    );
    let mut provider_mount = Box::pin(kernel.mount_in(scope_a.id(), provider));
    poll_pending(&mut provider_mount, "a provider missing its own dependency");

    let pending = kernel.snapshot();
    let dependent_row = find_plugin(&pending, scope_b.id(), "test.snapshot.b-dependent");
    match dependent_row.requirements() {
        [requirement] => assert_eq!(
            requirement.status(),
            &RequirementStatus::Missing {
                reason: PendingReason::ProviderNotMounted
            }
        ),
        other => panic!("expected one requirement, got {other:?}"),
    }
    let provider_row = find_plugin(&pending, scope_a.id(), "test.snapshot.a-provider");
    match provider_row.requirements() {
        [requirement] => assert_eq!(
            requirement.status(),
            &RequirementStatus::Missing {
                reason: PendingReason::ProviderNotMounted
            }
        ),
        other => panic!("expected one requirement, got {other:?}"),
    }

    let _other = expect_ok(scope_a.register(OTHER, Arc::new(9u32)));
    let _provider_handle = poll_ready(
        &mut provider_mount,
        "the provider mount after its dependency",
    );
    poll_pending(
        &mut dependent_mount,
        "a dependent whose provider lives in a sibling scope",
    );

    let snapshot = kernel.snapshot();
    let provider_row = find_plugin(&snapshot, scope_a.id(), "test.snapshot.a-provider");
    assert_eq!(provider_row.state(), PluginState::Active);
    assert!(
        provider_row.current().is_some(),
        "the provider generation must be active"
    );
    match provider_row.requirements() {
        [requirement] => match requirement.status() {
            RequirementStatus::Available { scope, .. } => {
                assert_eq!(
                    *scope,
                    scope_a.id(),
                    "the visible registration lives in the provider scope"
                );
            }
            other => panic!("expected an available requirement, got {other:?}"),
        },
        other => panic!("expected one requirement, got {other:?}"),
    }

    let dependent_row = find_plugin(&snapshot, scope_b.id(), "test.snapshot.b-dependent");
    assert_eq!(dependent_row.state(), PluginState::Pending);
    let operation = expect_some(dependent_row.operation(), "the pending dependent operation");
    assert_eq!(operation.missing().len(), 1);
    assert_eq!(
        operation.missing()[0].reason(),
        PendingReason::ProviderNotMounted,
        "a sibling provider must not be reported as an active provider"
    );
    match dependent_row.requirements() {
        [requirement] => assert_eq!(
            requirement.status(),
            &RequirementStatus::OutsideScope {
                registered_in: scope_a.id()
            },
            "the snapshot must name the scope that hides the provider"
        ),
        other => panic!("expected one requirement, got {other:?}"),
    }

    let scope_a_row = expect_some(snapshot.scope(scope_a.id()), "scope A");
    assert_eq!(scope_a_row.services().len(), 2);
    for name in [PROVIDER.name(), OTHER.name()] {
        let service = expect_some(
            scope_a_row
                .services()
                .iter()
                .find(|service| service.name() == name),
            "a service registered in scope A",
        );
        assert_eq!(service.owner_scope(), scope_a.id());
        assert_eq!(service.active_leases(), 0);
    }
    let scope_b_row = expect_some(snapshot.scope(scope_b.id()), "scope B");
    assert!(scope_b_row.services().is_empty());
    let root_row = expect_some(snapshot.scope(snapshot.root_scope()), "the root scope");
    assert!(root_row.services().is_empty());
}

#[test]
fn closing_a_scope_removes_its_records_and_reports_its_scope_close_drain() {
    let kernel = Kernel::new();
    let child = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let mounted = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount_in(child.id(), provider_factory("1.0.0", "scoped"))),
        "the scoped provider mount",
    ));

    child.close();
    let snapshot = kernel.snapshot();
    assert!(snapshot.scope(child.id()).is_none());
    expect_absent(&snapshot, child.id(), "test.snapshot.provider");
    assert!(snapshot.plugins().is_empty());

    let drain = match snapshot.pending_drains() {
        [drain] => drain,
        other => panic!("expected exactly one scope-close drain, got {other:?}"),
    };
    assert_eq!(drain.scope_id(), child.id());
    assert_eq!(drain.generation(), mounted.generation());
    assert_eq!(drain.origin(), PendingDrainOrigin::ScopeClosed);
    assert!(!drain.cancelled());
    assert_eq!(drain.effect_state(), EffectGroupState::Revoking);
    assert_eq!(drain.active_leases(), 0);
    assert_eq!(drain.pending_cleanups(), 1);

    let reports = poll_ready(
        &mut Box::pin(kernel.drain_pending()),
        "the scope-close pending drain",
    );
    assert_eq!(reports.len(), 1);
    assert!(kernel.snapshot().pending_drains().is_empty());
}

#[test]
fn a_completed_shutdown_is_visible_in_the_snapshot() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let _handle = mount_provider(&kernel, "1.0.0", "value");
    let _subscription = expect_ok(kernel.subscribe_notify(
        SIGNAL,
        SubscriptionScope::Exact(root),
        |_envelope, _context| Box::pin(async { Ok(()) }),
    ));

    let reports = poll_ready(&mut Box::pin(kernel.shutdown()), "the kernel shutdown");
    assert!(!reports.is_empty());

    let snapshot = kernel.snapshot();
    assert_eq!(snapshot.shutdown().stage(), ShutdownStage::Complete);
    assert!(!snapshot.shutdown().accepting_operations());
    assert_eq!(snapshot.shutdown().waiting_callers(), 0);
    assert!(!snapshot.shutdown().dropped_without_shutdown());
    assert!(snapshot.shutdown().skipped_drains().is_empty());
    assert!(snapshot.plugins().is_empty());
    assert!(snapshot.pending_drains().is_empty());
    assert_eq!(snapshot.scopes().len(), 1, "only the closed root remains");
    let scope = expect_some(snapshot.scope(root), "the root scope");
    assert!(scope.closed());
    assert!(scope.services().is_empty());
    assert!(snapshot.events().subscriptions().is_empty());
    assert_eq!(snapshot.events().diagnostics().published(), 0);
    assert_eq!(snapshot.events().diagnostics().active_handlers(), 0);
}

#[test]
fn an_active_handler_is_reported_as_draining_until_it_completes() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let handler_started = Arc::clone(&started);
    let handler_release = Arc::clone(&release);
    let subscription = expect_ok(kernel.subscribe_notify(
        SIGNAL,
        SubscriptionScope::Exact(root),
        move |_envelope, _context| {
            let started = Arc::clone(&handler_started);
            let release = Arc::clone(&handler_release);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                std::future::poll_fn(move |_context| {
                    if release.load(Ordering::SeqCst) {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            })
        },
    ));

    let mut emit = Box::pin(kernel.emit(SIGNAL, root, Arc::new(1u32)));
    poll_pending(&mut emit, "an event whose handler is still running");
    assert!(started.load(Ordering::SeqCst));

    let running = kernel.snapshot();
    assert_eq!(running.events().diagnostics().active_handlers(), 1);
    assert_eq!(running.events().diagnostics().draining(), 0);
    match running.events().subscriptions() {
        [row] => {
            assert_eq!(row.owner(), None);
            assert_eq!(row.generation(), None);
            assert!(row.published());
            assert!(!row.draining());
            assert_eq!(row.active_handlers(), 1);
        }
        other => panic!("expected one subscription, got {other:?}"),
    }

    subscription.close();
    let drained = kernel.snapshot();
    assert_eq!(drained.events().diagnostics().draining(), 1);
    assert_eq!(drained.events().diagnostics().active_handlers(), 1);
    match drained.events().subscriptions() {
        [row] => {
            assert_eq!(row.subscription(), subscription.id());
            assert!(row.draining());
            assert_eq!(row.active_handlers(), 1);
        }
        other => panic!("expected one draining subscription, got {other:?}"),
    }

    release.store(true, Ordering::SeqCst);
    let report = expect_ok(poll_ready(
        &mut emit,
        "the event after its handler completed",
    ));
    assert_eq!(report.invoked(), 1);

    let completed = kernel.snapshot();
    assert_eq!(completed.events().diagnostics().draining(), 0);
    assert_eq!(completed.events().diagnostics().active_handlers(), 0);
    assert_eq!(completed.events().diagnostics().published(), 0);
    assert!(completed.events().subscriptions().is_empty());
}

#[test]
fn a_loading_reload_reports_the_candidate_generation_without_losing_the_current_one() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let current = mount_provider(&kernel, "1.0.0", "first");
    let candidate = Arc::new(PendingLoadFactory {
        descriptor: descriptor("test.snapshot.provider", "2.0.0").provide(VALUE),
    });

    let mut reload = Box::pin(kernel.reload(candidate));
    poll_pending(&mut reload, "a reload whose candidate is still loading");

    let snapshot = kernel.snapshot();
    let plugin = find_plugin(&snapshot, root, "test.snapshot.provider");
    assert_eq!(plugin.state(), PluginState::Active);
    let current_generation = expect_some(plugin.current(), "the serving generation");
    assert_eq!(current_generation.generation(), current.generation());
    let operation = expect_some(plugin.operation(), "the loading operation");
    assert_eq!(operation.kind(), OperationKind::Reload);
    assert_eq!(operation.state(), PluginState::Loading);
    assert_eq!(operation.version().as_str(), "2.0.0");
    assert_ne!(operation.generation(), current.generation());
    match plugin.blocked_on() {
        Some(PluginBlockReason::WaitingForGeneration {
            operation: id,
            generation,
        }) => {
            assert_eq!(*id, operation.operation());
            assert_eq!(*generation, operation.generation());
        }
        other => panic!("expected a waiting-for-generation block reason, got {other:?}"),
    }

    drop(reload);
    let cancelled = kernel.snapshot();
    let plugin = find_plugin(&cancelled, root, "test.snapshot.provider");
    assert_eq!(plugin.state(), PluginState::Active);
    assert!(plugin.operation().is_none());
    let serving = expect_some(plugin.current(), "the serving generation");
    assert_eq!(serving.generation(), current.generation());
}

#[test]
fn a_snapshot_stays_readable_while_the_kernel_continues() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let empty = kernel.snapshot();
    assert!(empty.plugins().is_empty());

    let first = mount_provider(&kernel, "1.0.0", "first");
    let mounted = kernel.snapshot();
    assert_eq!(mounted.plugins().len(), 1);
    assert!(
        empty.plugins().is_empty(),
        "the earlier snapshot must keep its own data"
    );

    let replacement = provider_factory("2.0.0", "second");
    let outcome = expect_ok(poll_ready(
        &mut Box::pin(kernel.reload(replacement)),
        "the provider reload",
    ));
    let reloaded = kernel.snapshot();
    let plugin = find_plugin(&reloaded, root, "test.snapshot.provider");
    assert_eq!(plugin.version().as_str(), "2.0.0");
    let current = expect_some(plugin.current(), "the reloaded generation");
    assert_eq!(current.generation(), outcome.handle().generation());
    assert_ne!(current.generation(), first.generation());
    assert_eq!(
        mounted.plugins()[0].version().as_str(),
        "1.0.0",
        "the earlier snapshot must not follow the reload"
    );

    let _unloaded = expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(first.plugin())),
        "the provider unload",
    ));
    assert!(kernel.snapshot().plugins().is_empty());
    assert_eq!(
        reloaded.plugins().len(),
        1,
        "the earlier snapshot must not follow the unload"
    );

    // The earlier snapshots are still usable after every later operation.
    assert_eq!(empty.scopes().len(), 1);
    assert_eq!(mounted.plugins().len(), 1);
    assert_eq!(reloaded.plugins().len(), 1);
}

#[test]
fn a_pending_reload_keeps_its_current_generation_and_reports_a_revoked_provider() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let _host = expect_ok(kernel.scope().register(PROVIDER, Arc::new(11u32)));
    let dependent = factory(
        descriptor("test.snapshot.reloadable", "1.0.0").require(PROVIDER),
        |_context| Ok(()),
    );
    let first = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(dependent)),
        "the dependent mount",
    ));
    let first_generation = first.generation();

    expect_ok(kernel.scope().unregister(PROVIDER));
    let candidate = factory(
        descriptor("test.snapshot.reloadable", "2.0.0").require(PROVIDER),
        |_context| Ok(()),
    );
    let mut reload = Box::pin(kernel.reload(candidate));
    poll_pending(&mut reload, "a reload missing a revoked provider");

    let snapshot = kernel.snapshot();
    let plugin = find_plugin(&snapshot, root, "test.snapshot.reloadable");
    assert_eq!(plugin.state(), PluginState::Active);
    assert_eq!(plugin.version().as_str(), "1.0.0");
    let current = expect_some(plugin.current(), "the still-serving generation");
    assert_eq!(current.generation(), first_generation);
    let operation = expect_some(plugin.operation(), "the pending reload operation");
    assert_eq!(operation.kind(), OperationKind::Reload);
    assert_eq!(operation.state(), PluginState::Pending);
    assert_eq!(operation.version().as_str(), "2.0.0");
    assert_eq!(operation.missing().len(), 1);
    assert_eq!(
        operation.missing()[0].reason(),
        PendingReason::ProviderRevoked
    );
    match plugin.requirements() {
        [requirement] => assert_eq!(
            requirement.status(),
            &RequirementStatus::Missing {
                reason: PendingReason::ProviderRevoked
            }
        ),
        other => panic!("expected one requirement, got {other:?}"),
    }
    match plugin.blocked_on() {
        Some(PluginBlockReason::MissingServices { missing, .. }) => assert_eq!(*missing, 1),
        other => panic!("expected a missing-service block reason, got {other:?}"),
    }

    drop(reload);
    let cancelled = kernel.snapshot();
    let plugin = find_plugin(&cancelled, root, "test.snapshot.reloadable");
    assert_eq!(plugin.state(), PluginState::Active);
    assert!(plugin.operation().is_none());
    let current = expect_some(plugin.current(), "the current generation");
    assert_eq!(current.generation(), first_generation);
}

#[test]
fn a_snapshot_never_contains_service_values_event_payloads_or_credentials() {
    #[derive(Debug, PartialEq, Eq)]
    struct Credential {
        token: String,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct SecretPayload {
        text: String,
    }

    const CREDENTIAL: ServiceKey<Credential> = ServiceKey::new("test.snapshot.credential");
    const SECRET_EVENT: EventKey<SecretPayload> = EventKey::notify("test.snapshot.secret");

    const SERVICE_SECRET: &str = "service-secret-token-value";
    const PAYLOAD_SECRET: &str = "event-secret-payload-value";

    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let secretive = factory(
        descriptor("test.snapshot.secretive", "1.0.0").provide(CREDENTIAL),
        |context| {
            let _handle = context.register(
                CREDENTIAL,
                Arc::new(Credential {
                    token: String::from(SERVICE_SECRET),
                }),
            )?;
            Ok(())
        },
    );
    let _mounted = poll_ready(
        &mut Box::pin(kernel.mount(secretive)),
        "the secretive mount",
    );
    let _subscription = expect_ok(kernel.subscribe_notify(
        SECRET_EVENT,
        SubscriptionScope::Exact(root),
        |_envelope, _context| Box::pin(async { Ok(()) }),
    ));
    let _emitted = poll_ready(
        &mut Box::pin(kernel.emit(
            SECRET_EVENT,
            root,
            Arc::new(SecretPayload {
                text: String::from(PAYLOAD_SECRET),
            }),
        )),
        "the secret payload emit",
    );

    let snapshot = kernel.snapshot();
    let scope = expect_some(snapshot.scope(root), "the root scope");
    assert!(
        scope
            .services()
            .iter()
            .any(|service| service.name() == CREDENTIAL.name()),
        "the snapshot must still report the service identity"
    );
    assert_eq!(
        snapshot.events().subscriptions().len(),
        1,
        "the snapshot must still report the subscription"
    );

    let debug = format!("{snapshot:?}");
    let display = format!("{snapshot}");
    for secret in [SERVICE_SECRET, PAYLOAD_SECRET] {
        assert!(
            !debug.contains(secret),
            "Debug output leaked a secret value: {debug}"
        );
        assert!(
            !display.contains(secret),
            "Display output leaked a secret value: {display}"
        );
    }
    assert!(debug.contains(CREDENTIAL.name()));
    assert!(debug.contains("Credential"));
    assert!(display.contains("kernel snapshot"));
}

#[test]
fn the_snapshot_reports_the_activation_private_scope_separately() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let _handle = mount_provider(&kernel, "1.0.0", "value");

    let snapshot = kernel.snapshot();
    let root_row = expect_some(snapshot.scope(root), "the root scope");
    assert!(!root_row.is_activation_private());
    assert_eq!(root_row.children().len(), 1, "the private child is listed");
    let private = expect_some(
        snapshot.scope(root_row.children()[0]),
        "the activation-private scope",
    );
    assert!(private.is_activation_private());
    assert_eq!(private.parent(), Some(root));
    assert_eq!(private.visibility(), ScopeVisibility::Inherit);
    assert!(!private.closed());
}

#[test]
fn a_cancelled_shutdown_reports_the_running_stage_and_the_remaining_drain() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let _handle = mount_provider(&kernel, "1.0.0", "value");
    let lease = expect_ok(kernel.resolve_leased(VALUE));
    let cancellation = Cancellation::new();
    cancellation.cancel();

    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.shutdown_with_cancellation(&cancellation)),
        "a shutdown cancelled while a lease is held",
    ));
    assert_eq!(error.code(), KernelErrorCode::DrainCancelled);

    let snapshot = kernel.snapshot();
    assert!(!snapshot.shutdown().accepting_operations());
    assert_ne!(snapshot.shutdown().stage(), ShutdownStage::Complete);
    assert!(
        snapshot.shutdown().resumable(),
        "a cancelled shutdown keeps its work for a later call"
    );
    assert!(
        snapshot.plugins().is_empty(),
        "a cancelled shutdown moved its activations out of the plugin records"
    );
    assert!(snapshot.pending_drains().is_empty());

    drop(lease);
    let resumed = poll_ready(
        &mut Box::pin(kernel.shutdown()),
        "the resumed kernel shutdown",
    );
    assert!(
        !resumed.is_empty(),
        "the resumed shutdown drains its activation"
    );
    let completed = kernel.snapshot();
    assert_eq!(completed.shutdown().stage(), ShutdownStage::Complete);
    assert_eq!(completed.root_scope(), root);
    assert!(completed.plugins().is_empty());
    assert!(completed.pending_drains().is_empty());
}
