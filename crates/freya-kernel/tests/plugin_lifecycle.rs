//! Behavioural tests for transactional plugin activation, reversible effects,
//! service leases and the minimal supervisor.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    Cancellation, DrainReport, Effect, EffectGroup, EffectGroupState, Generation, Kernel,
    KernelError, KernelErrorCode, OwnerId, Plugin, PluginContext, PluginDescriptor, PluginFactory,
    PluginFuture, PluginId, PluginState, PluginVersion, Scope, ScopeId, ServiceKey,
};

const PROVIDED: ServiceKey<u32> = ServiceKey::new("test.plugin.provided");
const OPTIONAL: ServiceKey<u32> = ServiceKey::new("test.plugin.optional");
const UNDECLARED: ServiceKey<u32> = ServiceKey::new("test.plugin.undeclared");
const RELOAD_FAILED: ServiceKey<u32> = ServiceKey::new("test.plugin.reload-failed");
const PRIVATE: ServiceKey<u32> = ServiceKey::new("test.plugin.private");
const PUBLIC_A: ServiceKey<u32> = ServiceKey::new("test.plugin.public-a");
const PUBLIC_B: ServiceKey<u32> = ServiceKey::new("test.plugin.public-b");

fn plugin_id(name: &'static str) -> PluginId {
    PluginId::new(name)
}

fn descriptor(name: impl Into<PluginId>, version: impl Into<PluginVersion>) -> PluginDescriptor {
    PluginDescriptor::new(name.into(), version.into())
}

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

/// Polls a future exactly once and requires it to be ready.
///
/// The tests use this instead of a runtime so a future that would wait
/// forever fails immediately with the future name and the reason instead of
/// hanging the test binary.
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

fn expect_code(error: &KernelError, expected: KernelErrorCode) {
    assert_eq!(error.code(), expected, "unexpected error: {error}");
}

/// Polls a pinned future once and fails if it is ready.
///
/// Only the reload test needs to observe a deliberate Pending state: the new
/// generation is published before the old lease is released. The test drops
/// that lease and polls again; there is no loop, sleep or spin.
fn poll_pending<F: Future>(future: Pin<&mut F>, context: &mut Context<'_>) {
    match future.poll(context) {
        Poll::Pending => {}
        Poll::Ready(_) => panic!("future completed before the test released the old lease"),
    }
}

fn poll_ready<F: Future>(future: Pin<&mut F>, context: &mut Context<'_>) -> F::Output {
    match future.poll(context) {
        Poll::Ready(output) => output,
        Poll::Pending => {
            panic!("future returned Pending; the test expected deterministic readiness")
        }
    }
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

/// A factory that constructs a fresh [`TestPlugin`] for every activation.
struct TestFactory {
    descriptor: PluginDescriptor,
    load_body: Arc<LoadBody>,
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

fn factory<F>(descriptor: PluginDescriptor, load_body: F) -> Arc<dyn PluginFactory>
where
    F: Fn(PluginContext) -> Result<(), KernelError> + Send + Sync + 'static,
{
    Arc::new(TestFactory {
        descriptor,
        load_body: Arc::new(load_body),
        created: Arc::new(AtomicUsize::new(0)),
    })
}

fn factory_creating<F>(descriptor: PluginDescriptor, create: F) -> Arc<dyn PluginFactory>
where
    F: Fn() -> Box<dyn Plugin> + Send + Sync + 'static,
{
    struct InstanceFactory {
        descriptor: PluginDescriptor,
        create: Box<dyn Fn() -> Box<dyn Plugin> + Send + Sync>,
    }

    impl PluginFactory for InstanceFactory {
        fn descriptor(&self) -> &PluginDescriptor {
            &self.descriptor
        }

        fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
            Ok((self.create)())
        }
    }

    Arc::new(InstanceFactory {
        descriptor,
        create: Box::new(create),
    })
}

fn service_factory(
    name: impl Into<PluginId>,
    version: &'static str,
    value: u32,
) -> Arc<dyn PluginFactory> {
    let descriptor = descriptor(name, version).provide(PROVIDED);
    factory(descriptor, move |context| {
        let _handle = context.register(PROVIDED, Arc::new(value))?;
        Ok(())
    })
}

#[test]
fn new_error_codes_have_stable_spellings() {
    assert_eq!(
        KernelErrorCode::UndeclaredService.as_str(),
        "UNDECLARED_SERVICE"
    );
    assert_eq!(
        KernelErrorCode::DependencyUnavailable.as_str(),
        "DEPENDENCY_UNAVAILABLE"
    );
    assert_eq!(
        KernelErrorCode::DuplicatePlugin.as_str(),
        "DUPLICATE_PLUGIN"
    );
    assert_eq!(
        KernelErrorCode::PluginLoadFailed.as_str(),
        "PLUGIN_LOAD_FAILED"
    );
    assert_eq!(
        KernelErrorCode::InvalidStateTransition.as_str(),
        "INVALID_STATE_TRANSITION"
    );
    assert_eq!(
        KernelErrorCode::EffectDrainFailed.as_str(),
        "EFFECT_DRAIN_FAILED"
    );
    assert_eq!(KernelErrorCode::DrainSkipped.as_str(), "DRAIN_SKIPPED");
    assert_eq!(
        KernelErrorCode::ProvideNotDeclared.as_str(),
        "PROVIDE_NOT_DECLARED"
    );
    assert_eq!(KernelErrorCode::DrainCancelled.as_str(), "DRAIN_CANCELLED");
    assert_eq!(
        KernelErrorCode::DependencyCycle.as_str(),
        "DEPENDENCY_CYCLE"
    );
    assert_eq!(KernelErrorCode::SelfDependency.as_str(), "SELF_DEPENDENCY");
    assert_eq!(
        KernelErrorCode::OperationCancelled.as_str(),
        "OPERATION_CANCELLED"
    );
    assert_eq!(
        KernelErrorCode::ReloadAlreadyPending.as_str(),
        "RELOAD_ALREADY_PENDING"
    );
    assert_eq!(
        KernelErrorCode::EventModeMismatch.as_str(),
        "EVENT_MODE_MISMATCH"
    );
    assert_eq!(
        KernelErrorCode::EventHandlerFailed.as_str(),
        "EVENT_HANDLER_FAILED"
    );
    assert_eq!(
        KernelErrorCode::EventReentrancyLimit.as_str(),
        "EVENT_REENTRANCY_LIMIT"
    );
    assert_eq!(
        KernelErrorCode::EventDispatchCancelled.as_str(),
        "EVENT_DISPATCH_CANCELLED"
    );
    assert_eq!(
        KernelErrorCode::StaleGeneration.as_str(),
        "STALE_GENERATION"
    );
    assert_eq!(KernelErrorCode::AdapterFailed.as_str(), "ADAPTER_FAILED");
}

#[test]
fn illegal_lifecycle_transitions_are_rejected_without_changing_state() {
    let plugin = plugin_id("test.lifecycle");
    let mut state = PluginState::Pending;
    expect_ok(state.transition_to(PluginState::Loading, plugin.clone()));

    let error = expect_err(state.transition_to(PluginState::Disposed, plugin.clone()));
    expect_code(&error, KernelErrorCode::InvalidStateTransition);
    assert_eq!(state, PluginState::Loading);

    expect_ok(state.transition_to(PluginState::Failed, plugin.clone()));
    expect_ok(state.transition_to(PluginState::Unloading, plugin.clone()));
    expect_ok(state.transition_to(PluginState::Disposed, plugin.clone()));
    assert!(!state.can_transition_to(PluginState::Active));
}

#[test]
fn load_failure_rolls_back_public_services_and_marks_the_plugin_failed() {
    let kernel = Kernel::new();
    let factory = factory(
        descriptor("test.failing", "1.0.0").provide(PROVIDED),
        |context| {
            let _staged = context.register(PROVIDED, Arc::new(7))?;
            Err(KernelError::ServiceNotFound {
                service: "test.forced-failure".into(),
                scope: context.scope_id(),
            })
        },
    );

    let error = expect_err(ready(kernel.mount(factory)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed {
            source, cleanup, ..
        } => {
            expect_code(source, KernelErrorCode::ServiceNotFound);
            assert!(cleanup.is_empty(), "rollback should be clean");
        }
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }

    assert_eq!(
        kernel.plugin_state(plugin_id("test.failing")),
        Some(PluginState::Failed)
    );
    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ServiceNotFound,
    );
    assert_code(kernel.resolve(PROVIDED), KernelErrorCode::ServiceNotFound);
}

#[test]
fn registrations_stay_staged_until_the_load_transaction_succeeds() {
    let kernel = Kernel::new();
    let scope = kernel.scope().clone();
    let plugin = factory(
        descriptor("test.staging", "1.0.0").provide(PROVIDED),
        move |context| {
            let _handle = context.register(PROVIDED, Arc::new(61))?;
            assert!(
                scope.resolve(PROVIDED).is_err(),
                "a staged registration must not be visible before publication"
            );
            Ok(())
        },
    );

    expect_ok(ready(kernel.mount(plugin)));
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &61);
}

#[test]
fn a_plugin_that_revokes_its_own_group_during_load_cannot_publish_staged_entries() {
    let kernel = Kernel::new();
    let plugin = factory(
        descriptor("test.self-revoke", "1.0.0").provide(PROVIDED),
        |context| {
            let _handle = context.register(PROVIDED, Arc::new(63))?;
            context.effect_group().revoke();
            Ok(())
        },
    );

    let error = expect_err(ready(kernel.mount(plugin)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed { source, .. } => {
            expect_code(source, KernelErrorCode::InvalidStateTransition);
        }
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }
    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ServiceNotFound,
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.self-revoke")),
        Some(PluginState::Failed)
    );
}

#[test]
fn undeclared_service_resolution_is_rejected_even_when_visible() {
    let kernel = Kernel::new();
    let provider = factory(
        descriptor("test.provider", "1.0.0").provide(UNDECLARED),
        |context| {
            let _handle = context.register(UNDECLARED, Arc::new(9))?;
            Ok(())
        },
    );
    expect_ok(ready(kernel.mount(provider)));

    let consumer = factory(descriptor("test.consumer", "1.0.0"), |context| {
        let _leased = context.resolve(UNDECLARED)?;
        Ok(())
    });

    let error = expect_err(ready(kernel.mount(consumer)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed { source, .. } => {
            expect_code(source, KernelErrorCode::UndeclaredService);
            assert!(format!("{source}").contains(UNDECLARED.name()));
        }
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }
    assert_eq!(
        kernel.plugin_state(plugin_id("test.consumer")),
        Some(PluginState::Failed)
    );
}

#[test]
fn optional_injections_never_gate_activation() {
    let kernel = Kernel::new();
    let optional = factory(
        descriptor("test.optional", "1.0.0")
            .optional_require(OPTIONAL)
            .provide(PROVIDED),
        |context| {
            let _handle = context.register(PROVIDED, Arc::new(11))?;
            assert!(
                context.resolve(OPTIONAL).is_err(),
                "a missing optional service must stay unresolved at load time"
            );
            Ok(())
        },
    );
    let handle = expect_ok(ready(kernel.mount(optional)));
    assert_eq!(handle.state(), PluginState::Active);
    assert_eq!(
        expect_ok(kernel.resolve(PROVIDED)).value(),
        &11,
        "optional dependency must not block activation"
    );
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn unload_revokes_services_and_a_second_unload_is_idempotent() {
    let kernel = Kernel::new();
    let id = plugin_id("test.unload");
    let handle = expect_ok(ready(kernel.mount(service_factory(
        "test.unload",
        "1.0.0",
        21,
    ))));
    assert_eq!(
        handle.generation(),
        kernel
            .plugin_handle(&id)
            .map(|h| h.generation())
            .unwrap_or_else(|| panic!("plugin handle should exist"))
    );

    let issued = expect_ok(kernel.resolve(PROVIDED));
    assert_eq!(issued.value(), &21);

    let outcome = expect_ok(ready(kernel.unload(&id)));
    let outcome = match outcome {
        Some(outcome) => outcome,
        None => panic!("first unload must report the removed activation"),
    };
    assert_eq!(outcome.plugin(), id);
    match outcome.report() {
        Some(report) => assert!(report.is_clean(), "drain should be clean: {report:?}"),
        None => panic!("an active plugin must have a drain report"),
    }

    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ServiceNotFound,
    );
    assert_eq!(issued.value(), &21, "issued handles remain snapshots");

    let second = expect_ok(ready(kernel.unload(&id)));
    assert!(second.is_none(), "second unload is idempotent");
    assert_eq!(kernel.plugin_state(&id), None);
}

struct StoppingPlugin {
    descriptor: PluginDescriptor,
    scope: Scope,
    stopped: Arc<AtomicBool>,
}

impl Plugin for StoppingPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        Box::pin(async move {
            let _handle = context.register(PROVIDED, Arc::new(71))?;
            Ok(())
        })
    }

    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        let scope = self.scope.clone();
        let stopped = Arc::clone(&self.stopped);
        Box::pin(async move {
            assert!(
                scope.resolve(PROVIDED).is_err(),
                "stop must run after synchronous revoke removed the service"
            );
            stopped.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[test]
fn unload_revokes_before_calling_the_optional_stop_hook() {
    let kernel = Kernel::new();
    let stopped = Arc::new(AtomicBool::new(false));
    let scope = kernel.scope().clone();
    let stop_flag = Arc::clone(&stopped);
    let plugin = factory_creating(
        descriptor("test.stop", "1.0.0").provide(PROVIDED),
        move || {
            Box::new(StoppingPlugin {
                descriptor: descriptor("test.stop", "1.0.0").provide(PROVIDED),
                scope: scope.clone(),
                stopped: Arc::clone(&stop_flag),
            })
        },
    );

    expect_ok(ready(kernel.mount(plugin)));
    expect_ok(ready(kernel.unload(plugin_id("test.stop"))));
    assert!(stopped.load(Ordering::SeqCst));
}

#[test]
fn duplicate_plugin_id_is_rejected_while_the_first_is_mounted() {
    let kernel = Kernel::new();
    expect_ok(ready(kernel.mount(service_factory(
        "test.duplicate",
        "1.0.0",
        1,
    ))));

    let duplicate = expect_err(ready(kernel.mount(service_factory(
        "test.duplicate",
        "2.0.0",
        2,
    ))));
    expect_code(&duplicate, KernelErrorCode::DuplicatePlugin);
    assert_eq!(
        expect_ok(kernel.resolve(PROVIDED)).value(),
        &1,
        "rejected duplicate must not publish or replace the first activation"
    );
}

#[test]
fn reload_publishes_a_new_generation_and_old_leases_gate_the_old_drain() {
    let kernel = Kernel::new();
    let id = plugin_id("test.reload");
    let first = expect_ok(ready(kernel.mount(service_factory(
        id.as_str(),
        "1.0.0",
        1,
    ))));
    let old_generation = first.generation();
    let old_handle = expect_ok(kernel.resolve(PROVIDED));
    let old_leased = expect_ok(kernel.resolve_leased(PROVIDED));
    assert_eq!(old_leased.lease().active_lease_count(), 1);
    assert_eq!(old_handle.active_lease_count(), 1);
    let (old_leased_handle, old_lease) = old_leased.into_parts();
    assert_eq!(old_leased_handle.value(), &1);

    let mut reload = Box::pin(kernel.reload(service_factory(id.as_str(), "2.0.0", 2)));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    poll_pending(reload.as_mut(), &mut context);

    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("reload must leave an active record"));
    assert_eq!(current.state(), PluginState::Active);
    assert_ne!(current.generation(), old_generation);
    assert!(current.generation() > old_generation);

    let new_handle = expect_ok(kernel.resolve(PROVIDED));
    assert_eq!(new_handle.value(), &2);
    assert_eq!(new_handle.generation(), current.generation());
    assert_ne!(new_handle.id(), old_handle.id());
    assert_eq!(new_handle.id(), expect_ok(kernel.resolve(PROVIDED)).id());

    assert_eq!(old_handle.value(), &1);
    assert_eq!(old_leased_handle.value(), &1);
    assert_eq!(old_lease.generation(), old_generation);
    assert_eq!(old_lease.active_lease_count(), 1);

    drop(old_lease);
    assert_eq!(old_handle.active_lease_count(), 0);

    let outcome = expect_ok(poll_ready(reload.as_mut(), &mut context));
    assert_eq!(outcome.previous_generation(), old_generation);
    assert_eq!(outcome.handle().generation(), current.generation());
    assert!(
        outcome.previous_drain().is_clean(),
        "old generation drain should be clean: {:?}",
        outcome.previous_drain()
    );
    assert_eq!(old_handle.value(), &1, "old handles stay valid snapshots");
}

#[test]
fn failed_reload_keeps_the_previous_generation_active() {
    let kernel = Kernel::new();
    let id = plugin_id("test.reload-failure");
    let first = expect_ok(ready(kernel.mount(service_factory(
        id.as_str(),
        "1.0.0",
        51,
    ))));
    let old_generation = first.generation();

    let failing = factory(
        descriptor(id.as_str(), "2.0.0").provide(RELOAD_FAILED),
        |context| {
            let _staged = context.register(RELOAD_FAILED, Arc::new(52))?;
            Err(KernelError::ServiceNotFound {
                service: "test.reload-failure".into(),
                scope: context.scope_id(),
            })
        },
    );
    let error = expect_err(ready(kernel.reload(failing)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);

    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("old activation must remain active"));
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(current.generation(), old_generation);
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &51);
    assert_code(
        kernel.scope().resolve(RELOAD_FAILED),
        KernelErrorCode::ServiceNotFound,
    );
}

#[test]
fn drain_collects_a_cleanup_failure_and_keeps_running_remaining_cleanups() {
    let scope = Scope::new_root();
    let group = EffectGroup::new(
        plugin_id("test.effects"),
        OwnerId::allocate(),
        Generation::allocate(),
    );
    let log = Arc::new(Mutex::new(Vec::new()));
    let failure_scope = scope.id();

    let first_log = Arc::clone(&log);
    expect_ok(group.add(Effect::new(
        "first",
        || {},
        move || {
            let log = Arc::clone(&first_log);
            Box::pin(async move {
                lock_log(&log).push("first");
                Ok(())
            })
        },
    )));

    let second_log = Arc::clone(&log);
    expect_ok(group.add(Effect::new(
        "second",
        || {},
        move || {
            let log = Arc::clone(&second_log);
            Box::pin(async move {
                lock_log(&log).push("second");
                Err(KernelError::ServiceNotFound {
                    service: "cleanup.second".into(),
                    scope: failure_scope,
                })
            })
        },
    )));

    let report: DrainReport = ready(group.drain());
    assert_eq!(group.state(), EffectGroupState::Disposed);
    assert_eq!(report.failures().len(), 1);
    expect_code(&report.failures()[0], KernelErrorCode::ServiceNotFound);
    assert_eq!(lock_log(&log).as_slice(), ["second", "first"]);
    let summary = expect_err(report.into_result());
    expect_code(&summary, KernelErrorCode::EffectDrainFailed);
}

#[test]
fn revoke_is_idempotent_rejects_new_effects_and_drop_still_revokes() {
    let group = EffectGroup::new(
        plugin_id("test.revoke"),
        OwnerId::allocate(),
        Generation::allocate(),
    );
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    expect_ok(group.add(Effect::new(
        "flag",
        move || flag.store(true, Ordering::SeqCst),
        || Box::pin(async { Ok(()) }),
    )));

    group.revoke();
    group.revoke();
    assert_eq!(group.state(), EffectGroupState::Revoking);
    assert!(dropped.load(Ordering::SeqCst));

    let error = expect_err(group.add(Effect::new("late", || {}, || Box::pin(async { Ok(()) }))));
    expect_code(&error, KernelErrorCode::InvalidStateTransition);

    let dropped_after = Arc::new(AtomicBool::new(false));
    let group_after = EffectGroup::new(
        plugin_id("test.drop"),
        OwnerId::allocate(),
        Generation::allocate(),
    );
    let flag_after = Arc::clone(&dropped_after);
    expect_ok(group_after.add(Effect::new(
        "drop",
        move || flag_after.store(true, Ordering::SeqCst),
        || Box::pin(async { Ok(()) }),
    )));
    drop(group_after);
    assert!(
        dropped_after.load(Ordering::SeqCst),
        "dropping the last group handle must still revoke"
    );
}

#[test]
fn leases_do_not_block_synchronous_reads_and_report_the_active_count() {
    let scope = Scope::new_root();
    let handle = expect_ok(scope.register(PROVIDED, Arc::new(31)));
    assert_eq!(scope.active_lease_count(handle.id()), Some(0));

    let leased = expect_ok(scope.resolve_leased(PROVIDED));
    assert_eq!(leased.value(), &31);
    assert_eq!(leased.lease().active_lease_count(), 1);
    assert_eq!(scope.active_lease_count(handle.id()), Some(1));

    assert_eq!(
        expect_ok(scope.resolve(PROVIDED)).value(),
        &31,
        "a lease must not block direct synchronous resolution"
    );

    let (issued, lease) = leased.into_parts();
    assert_eq!(issued.value(), &31);
    assert_eq!(lease.active_lease_count(), 1);
    drop(lease);
    assert_eq!(handle.active_lease_count(), 0);
}

#[test]
fn dropping_the_kernel_revokes_published_services() {
    let kernel = Kernel::new();
    let scope = kernel.scope().clone();
    expect_ok(ready(kernel.mount(service_factory(
        "test.drop-kernel",
        "1.0.0",
        41,
    ))));
    assert_eq!(expect_ok(scope.resolve(PROVIDED)).value(), &41);

    drop(kernel);
    assert_code(scope.resolve(PROVIDED), KernelErrorCode::ScopeClosed);
}

fn lock_log<'a>(log: &'a Mutex<Vec<&'static str>>) -> std::sync::MutexGuard<'a, Vec<&'static str>> {
    match log.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_context(cell: &Mutex<Option<PluginContext>>) -> MutexGuard<'_, Option<PluginContext>> {
    match cell.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn captured_scope_id(cell: &Arc<Mutex<Option<PluginContext>>>) -> ScopeId {
    match lock_context(cell).as_ref() {
        Some(context) => context.scope_id(),
        None => panic!("the plugin did not publish its context for the test"),
    }
}

fn isolated_factory(
    name: impl Into<PluginId>,
    private_value: u32,
    public_key: ServiceKey<u32>,
    public_value: u32,
    captured: Arc<Mutex<Option<PluginContext>>>,
) -> Arc<dyn PluginFactory> {
    let registered = public_key.clone();
    let descriptor = descriptor(name, "1.0.0")
        .optional_require(PRIVATE)
        .optional_require(PUBLIC_B)
        .provide(public_key);
    factory(descriptor, move |context| {
        let private = context.register_private(PRIVATE, Arc::new(private_value))?;
        assert_eq!(private.value(), &private_value);
        let _public = context.register(registered.clone(), Arc::new(public_value))?;
        *lock_context(&captured) = Some(context);
        Ok(())
    })
}

fn context_resolve(
    cell: &Arc<Mutex<Option<PluginContext>>>,
    key: ServiceKey<u32>,
) -> Result<u32, KernelError> {
    let context = lock_context(cell);
    let context = match context.as_ref() {
        Some(context) => context,
        None => panic!("the plugin did not publish its context for the test"),
    };
    context.resolve(key).map(|service| *service.value())
}

#[test]
fn plugin_activations_isolate_private_services_and_publish_only_provided_ones() {
    let kernel = Kernel::new();
    let a_context = Arc::new(Mutex::new(None));
    let b_context = Arc::new(Mutex::new(None));

    expect_ok(ready(kernel.mount(isolated_factory(
        "test.isolation-a",
        11,
        PUBLIC_A,
        1,
        Arc::clone(&a_context),
    ))));
    expect_ok(ready(kernel.mount(isolated_factory(
        "test.isolation-b",
        22,
        PUBLIC_B,
        2,
        Arc::clone(&b_context),
    ))));

    let a_scope_id = captured_scope_id(&a_context);
    let b_scope_id = captured_scope_id(&b_context);
    assert_ne!(
        a_scope_id, b_scope_id,
        "each activation must own a distinct private scope"
    );

    assert_code(
        kernel.scope().resolve(PRIVATE),
        KernelErrorCode::ServiceOutsideScope,
    );
    assert_eq!(expect_ok(kernel.resolve(PUBLIC_A)).value(), &1);
    assert_eq!(expect_ok(kernel.resolve(PUBLIC_B)).value(), &2);

    assert_eq!(
        expect_ok(context_resolve(&a_context, PRIVATE)),
        11,
        "a context resolves its own private service"
    );
    assert_eq!(
        expect_ok(context_resolve(&b_context, PRIVATE)),
        22,
        "a private service with the same name is isolated per activation"
    );
    assert_eq!(
        expect_ok(context_resolve(&a_context, PUBLIC_B)),
        2,
        "a private scope inherits the shared provider services"
    );

    let a_private = expect_ok(kernel.scope().find_scope(a_scope_id));
    let b_private = expect_ok(kernel.scope().find_scope(b_scope_id));
    assert_eq!(expect_ok(a_private.resolve(PRIVATE)).value(), &11);
    assert_eq!(expect_ok(b_private.resolve(PRIVATE)).value(), &22);

    expect_ok(ready(kernel.unload(plugin_id("test.isolation-a"))));

    assert_code(
        kernel.scope().find_scope(a_scope_id),
        KernelErrorCode::ScopeNotFound,
    );
    assert_code(
        kernel.scope().resolve(PUBLIC_A),
        KernelErrorCode::ServiceNotFound,
    );
    assert_eq!(expect_ok(kernel.resolve(PUBLIC_B)).value(), &2);
    let b_private = expect_ok(kernel.scope().find_scope(b_scope_id));
    assert_eq!(
        expect_ok(b_private.resolve(PRIVATE)).value(),
        &22,
        "unloading one plugin must not revoke another plugin's private service"
    );
}

#[test]
fn publishing_an_undeclared_service_rolls_back_the_activation() {
    let kernel = Kernel::new();
    let failing = factory(
        descriptor("test.undeclared-publish", "1.0.0").provide(PROVIDED),
        |context| {
            let _staged = context.register(UNDECLARED, Arc::new(3))?;
            Ok(())
        },
    );

    let error = expect_err(ready(kernel.mount(failing)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed { source, .. } => {
            expect_code(source, KernelErrorCode::ProvideNotDeclared);
        }
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }
    assert_eq!(
        kernel.plugin_state(plugin_id("test.undeclared-publish")),
        Some(PluginState::Failed)
    );
    assert_code(
        kernel.scope().resolve(UNDECLARED),
        KernelErrorCode::ServiceNotFound,
    );
    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ServiceNotFound,
    );

    let consistent = factory(
        descriptor("test.declared-publish", "1.0.0").provide(PROVIDED),
        |context| {
            let _published = context.register(PROVIDED, Arc::new(4))?;
            Ok(())
        },
    );
    let handle = expect_ok(ready(kernel.mount(consistent)));
    assert_eq!(handle.state(), PluginState::Active);
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &4);
}

#[test]
fn a_conflicting_provider_publication_fails_the_mount_without_touching_the_existing_plugin() {
    let kernel = Kernel::new();
    let owner = expect_ok(ready(kernel.mount(service_factory(
        "test.conflict-owner",
        "1.0.0",
        1,
    ))));

    let failing = factory(
        descriptor("test.conflict", "1.0.0").provide(PROVIDED),
        |context| {
            let _staged = context.register(PROVIDED, Arc::new(2))?;
            Ok(())
        },
    );
    let error = expect_err(ready(kernel.mount(failing)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed {
            source, cleanup, ..
        } => {
            expect_code(source, KernelErrorCode::DuplicateService);
            assert!(cleanup.is_empty(), "rollback should be clean: {cleanup:?}");
        }
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }

    assert_eq!(
        kernel.plugin_state(plugin_id("test.conflict")),
        Some(PluginState::Failed)
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.conflict-owner")),
        Some(PluginState::Active)
    );
    let current = expect_ok(kernel.resolve(PROVIDED));
    assert_eq!(current.value(), &1);
    assert_eq!(current.generation(), owner.generation());
}

fn cleanup_factory(
    name: impl Into<PluginId>,
    version: &'static str,
    value: u32,
    cleaned: Arc<AtomicBool>,
) -> Arc<dyn PluginFactory> {
    let descriptor = descriptor(name, version).provide(PROVIDED);
    factory(descriptor, move |context| {
        let flag = Arc::clone(&cleaned);
        context.effect_group().add(Effect::new(
            "test.cleanup",
            || {},
            move || {
                let flag = Arc::clone(&flag);
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
            },
        ))?;
        let _service = context.register(PROVIDED, Arc::new(value))?;
        Ok(())
    })
}

#[test]
fn cancelling_a_reload_during_the_old_drain_keeps_the_new_generation_and_records_the_pending_drain()
{
    let kernel = Kernel::new();
    let id = plugin_id("test.cancel-reload");
    let first_cleaned = Arc::new(AtomicBool::new(false));
    let first = expect_ok(ready(kernel.mount(cleanup_factory(
        id.as_str(),
        "1.0.0",
        1,
        Arc::clone(&first_cleaned),
    ))));
    let old_generation = first.generation();
    let (old_handle, old_lease) = expect_ok(kernel.resolve_leased(PROVIDED)).into_parts();

    let cancellation = Cancellation::new();
    let second_cleaned = Arc::new(AtomicBool::new(false));
    let mut reload = Box::pin(kernel.reload_with_cancellation(
        cleanup_factory(id.as_str(), "2.0.0", 2, Arc::clone(&second_cleaned)),
        Some(&cancellation),
    ));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    poll_pending(reload.as_mut(), &mut context);

    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("reload must publish the new generation"));
    assert_eq!(current.state(), PluginState::Active);
    assert_ne!(current.generation(), old_generation);
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &2);
    assert!(
        !first_cleaned.load(Ordering::SeqCst),
        "the old cleanup must still wait for the old lease"
    );

    cancellation.cancel();
    let error = expect_err(poll_ready(reload.as_mut(), &mut context));
    expect_code(&error, KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled { active_leases, .. } => {
            assert_eq!(*active_leases, 1, "the error must report the live lease");
        }
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }
    assert_eq!(kernel.pending_drain_count(), 1);
    assert_eq!(kernel.plugin_state(&id), Some(PluginState::Active));
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &2);
    assert!(!first_cleaned.load(Ordering::SeqCst));

    drop(old_lease);
    let reports = ready(kernel.drain_pending());
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].generation(), old_generation);
    assert!(reports[0].is_clean(), "{:?}", reports[0]);
    assert!(
        first_cleaned.load(Ordering::SeqCst),
        "drain_pending must run the remaining cleanup"
    );
    assert_eq!(kernel.pending_drain_count(), 0);
    assert_eq!(old_handle.value(), &1);
}

#[test]
fn cancelling_an_unload_records_the_pending_drain_and_drain_pending_disposes_the_record() {
    let kernel = Kernel::new();
    let id = plugin_id("test.cancel-unload");
    let cleaned = Arc::new(AtomicBool::new(false));
    expect_ok(ready(kernel.mount(cleanup_factory(
        id.as_str(),
        "1.0.0",
        5,
        Arc::clone(&cleaned),
    ))));
    let (_handle, lease) = expect_ok(kernel.resolve_leased(PROVIDED)).into_parts();

    let cancellation = Cancellation::new();
    let mut unload = Box::pin(kernel.unload_with_cancellation(&id, Some(&cancellation)));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    poll_pending(unload.as_mut(), &mut context);

    cancellation.cancel();
    let error = expect_err(poll_ready(unload.as_mut(), &mut context));
    expect_code(&error, KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled { active_leases, .. } => assert_eq!(*active_leases, 1),
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }

    assert_eq!(kernel.plugin_state(&id), Some(PluginState::Unloading));
    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ServiceNotFound,
    );
    assert_eq!(kernel.pending_drain_count(), 1);

    drop(lease);
    let reports = ready(kernel.drain_pending());
    assert_eq!(reports.len(), 1);
    assert!(reports[0].is_clean(), "{:?}", reports[0]);
    assert!(
        cleaned.load(Ordering::SeqCst),
        "the pending drain must execute the cleanup"
    );
    assert_eq!(kernel.plugin_state(&id), None);
    assert_eq!(kernel.pending_drain_count(), 0);
}

struct ShutdownPlugin {
    descriptor: PluginDescriptor,
    scope: Scope,
    stopped: Arc<AtomicBool>,
    cleaned: Arc<AtomicBool>,
}

impl Plugin for ShutdownPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        let cleaned = Arc::clone(&self.cleaned);
        Box::pin(async move {
            context.effect_group().add(Effect::new(
                "test.shutdown-cleanup",
                || {},
                move || {
                    let cleaned = Arc::clone(&cleaned);
                    Box::pin(async move {
                        cleaned.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                },
            ))?;
            let _service = context.register(PROVIDED, Arc::new(5))?;
            Ok(())
        })
    }

    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        let scope = self.scope.clone();
        let stopped = Arc::clone(&self.stopped);
        Box::pin(async move {
            assert!(
                scope.resolve(PROVIDED).is_err(),
                "shutdown must revoke before calling the stop hook"
            );
            stopped.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[test]
fn shutdown_revokes_stops_drains_and_closes_the_scope_and_is_idempotent() {
    let kernel = Kernel::new();
    let diagnostics = kernel.diagnostics();
    let stopped = Arc::new(AtomicBool::new(false));
    let cleaned = Arc::new(AtomicBool::new(false));
    let scope = kernel.scope().clone();
    let stop_flag = Arc::clone(&stopped);
    let clean_flag = Arc::clone(&cleaned);
    let plugin = factory_creating(
        descriptor("test.shutdown", "1.0.0").provide(PROVIDED),
        move || {
            Box::new(ShutdownPlugin {
                descriptor: descriptor("test.shutdown", "1.0.0").provide(PROVIDED),
                scope: scope.clone(),
                stopped: Arc::clone(&stop_flag),
                cleaned: Arc::clone(&clean_flag),
            })
        },
    );
    expect_ok(ready(kernel.mount(plugin)));
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &5);

    let reports = ready(kernel.shutdown());
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].plugin(), plugin_id("test.shutdown"));
    match reports[0].report() {
        Some(report) => assert!(report.is_clean(), "{report:?}"),
        None => panic!("an active plugin must report its drain"),
    }
    assert!(
        stopped.load(Ordering::SeqCst),
        "shutdown must run stop hooks"
    );
    assert!(cleaned.load(Ordering::SeqCst), "shutdown must run cleanups");
    assert!(kernel.scope().is_closed());
    assert_code(
        kernel.scope().resolve(PROVIDED),
        KernelErrorCode::ScopeClosed,
    );
    assert!(kernel.pending_operations().is_empty());

    let second = ready(kernel.shutdown());
    assert!(second.is_empty(), "shutdown must be idempotent");
    assert!(!diagnostics.dropped_without_shutdown());
}

#[test]
fn dropping_a_kernel_without_shutdown_records_a_skipped_drain_diagnostic() {
    let kernel = Kernel::new();
    let diagnostics = kernel.diagnostics();
    let scope = kernel.scope().clone();
    expect_ok(ready(kernel.mount(service_factory(
        "test.drop-diagnostics",
        "1.0.0",
        41,
    ))));

    drop(kernel);

    assert!(diagnostics.dropped_without_shutdown());
    let skipped = diagnostics.skipped_drains();
    assert_eq!(skipped.len(), 1);
    expect_code(&skipped[0], KernelErrorCode::DrainSkipped);
    assert_code(scope.resolve(PROVIDED), KernelErrorCode::ScopeClosed);
}

const SHRINK_KEPT: ServiceKey<u32> = ServiceKey::new("test.shrink.kept");
const SHRINK_DROPPED: ServiceKey<u32> = ServiceKey::new("test.shrink.dropped");
const TYPED: ServiceKey<u32> = ServiceKey::new("test.typed.reload");
const TYPED_TEXT: ServiceKey<String> = ServiceKey::new("test.typed.reload");

#[test]
fn a_reload_that_shrinks_its_provides_revokes_the_dropped_name() {
    let kernel = Kernel::new();
    let id = plugin_id("test.shrink");
    let wide = factory(
        descriptor(id.as_str(), "1.0.0")
            .provide(SHRINK_KEPT)
            .provide(SHRINK_DROPPED),
        |context| {
            let _kept = context.register(SHRINK_KEPT, Arc::new(10))?;
            let _dropped = context.register(SHRINK_DROPPED, Arc::new(20))?;
            Ok(())
        },
    );
    let _mounted = expect_ok(ready(kernel.mount(wide)));
    assert_eq!(expect_ok(kernel.resolve(SHRINK_DROPPED)).value(), &20);
    let revision = kernel.scope().revision();

    let narrow = factory(
        descriptor(id.as_str(), "2.0.0").provide(SHRINK_KEPT),
        |context| {
            let _kept = context.register(SHRINK_KEPT, Arc::new(11))?;
            Ok(())
        },
    );
    let _outcome = expect_ok(ready(kernel.reload(narrow)));

    assert_eq!(expect_ok(kernel.resolve(SHRINK_KEPT)).value(), &11);
    assert_code(
        kernel.scope().resolve(SHRINK_DROPPED),
        KernelErrorCode::ServiceNotFound,
    );
    assert!(
        kernel.scope().revision() > revision,
        "a reload that removes a provided service must advance the tree revision"
    );
}

#[test]
fn a_reload_cannot_replace_a_provided_service_with_a_different_type() {
    let kernel = Kernel::new();
    let id = plugin_id("test.typed.reload");
    let first = factory(descriptor(id.as_str(), "1.0.0").provide(TYPED), |context| {
        let _handle = context.register(TYPED, Arc::new(1))?;
        Ok(())
    });
    let mounted = expect_ok(ready(kernel.mount(first)));
    let generation = mounted.generation();

    let wrong = factory(
        descriptor(id.as_str(), "2.0.0").provide(TYPED_TEXT),
        |context| {
            let _handle = context.register(TYPED_TEXT, Arc::new(String::from("two")))?;
            Ok(())
        },
    );
    let error = expect_err(ready(kernel.reload(wrong)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    match &error {
        KernelError::PluginLoadFailed { source, .. } => {
            expect_code(source, KernelErrorCode::ServiceTypeMismatch);
        }
        other => panic!("expected a plugin load failure, got {other}"),
    }

    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("a rejected reload must keep the old activation"));
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(current.generation(), generation);
    assert_eq!(expect_ok(kernel.resolve(TYPED)).value(), &1);
    assert_code(
        kernel.scope().resolve(TYPED_TEXT),
        KernelErrorCode::ServiceTypeMismatch,
    );
}
