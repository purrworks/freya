//! Behavioural tests for transactional plugin activation, reversible effects,
//! service leases and the minimal supervisor.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    DrainReport, Effect, EffectGroup, EffectGroupState, Generation, Kernel, KernelError,
    KernelErrorCode, OwnerId, Plugin, PluginContext, PluginDescriptor, PluginFuture, PluginId,
    PluginState, PluginVersion, Scope, ServiceKey,
};

const PROVIDED: ServiceKey<u32> = ServiceKey::new("test.plugin.provided");
const REQUIRED: ServiceKey<u32> = ServiceKey::new("test.plugin.required");
const OPTIONAL: ServiceKey<u32> = ServiceKey::new("test.plugin.optional");
const UNDECLARED: ServiceKey<u32> = ServiceKey::new("test.plugin.undeclared");
const RELOAD_FAILED: ServiceKey<u32> = ServiceKey::new("test.plugin.reload-failed");

fn plugin_id(name: &'static str) -> PluginId {
    PluginId::new(name)
}

fn descriptor(name: &'static str, version: &'static str) -> PluginDescriptor {
    PluginDescriptor::new(plugin_id(name), PluginVersion::new(version))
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

struct TestPlugin {
    descriptor: PluginDescriptor,
    load_body: Box<dyn Fn(PluginContext) -> Result<(), KernelError> + Send + Sync>,
}

impl TestPlugin {
    fn new<F>(descriptor: PluginDescriptor, load_body: F) -> Self
    where
        F: Fn(PluginContext) -> Result<(), KernelError> + Send + Sync + 'static,
    {
        Self {
            descriptor,
            load_body: Box::new(load_body),
        }
    }
}

impl Plugin for TestPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        let load_body = &self.load_body;
        Box::pin(async move { load_body(context) })
    }
}

fn service_plugin(name: &'static str, version: &'static str, value: u32) -> Box<dyn Plugin> {
    let descriptor = descriptor(name, version).provide(PROVIDED);
    Box::new(TestPlugin::new(descriptor, move |context| {
        let _handle = context.register(PROVIDED, Arc::new(value))?;
        Ok(())
    }))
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
}

#[test]
fn illegal_lifecycle_transitions_are_rejected_without_changing_state() {
    let plugin = plugin_id("test.lifecycle");
    let mut state = PluginState::Pending;
    expect_ok(state.transition_to(PluginState::Loading, plugin));

    let error = expect_err(state.transition_to(PluginState::Disposed, plugin));
    expect_code(&error, KernelErrorCode::InvalidStateTransition);
    assert_eq!(state, PluginState::Loading);

    expect_ok(state.transition_to(PluginState::Failed, plugin));
    expect_ok(state.transition_to(PluginState::Unloading, plugin));
    expect_ok(state.transition_to(PluginState::Disposed, plugin));
    assert!(!state.can_transition_to(PluginState::Active));
}

#[test]
fn load_failure_rolls_back_public_services_and_marks_the_plugin_failed() {
    let kernel = Kernel::new();
    let plugin = TestPlugin::new(
        descriptor("test.failing", "1.0.0").provide(PROVIDED),
        |context| {
            let _staged = context.register(PROVIDED, Arc::new(7))?;
            Err(KernelError::ServiceNotFound {
                service: "test.forced-failure",
                scope: context.scope_id(),
            })
        },
    );

    let error = expect_err(ready(kernel.mount(Box::new(plugin))));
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
    let plugin = TestPlugin::new(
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

    expect_ok(ready(kernel.mount(Box::new(plugin))));
    assert_eq!(expect_ok(kernel.resolve(PROVIDED)).value(), &61);
}

#[test]
fn a_plugin_that_revokes_its_own_group_during_load_cannot_publish_staged_entries() {
    let kernel = Kernel::new();
    let plugin = TestPlugin::new(
        descriptor("test.self-revoke", "1.0.0").provide(PROVIDED),
        |context| {
            let _handle = context.register(PROVIDED, Arc::new(63))?;
            context.effect_group().revoke();
            Ok(())
        },
    );

    let error = expect_err(ready(kernel.mount(Box::new(plugin))));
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
    let provider = TestPlugin::new(
        descriptor("test.provider", "1.0.0").provide(UNDECLARED),
        |context| {
            let _handle = context.register(UNDECLARED, Arc::new(9))?;
            Ok(())
        },
    );
    expect_ok(ready(kernel.mount(Box::new(provider))));

    let consumer = TestPlugin::new(descriptor("test.consumer", "1.0.0"), |context| {
        let _leased = context.resolve(UNDECLARED)?;
        Ok(())
    });

    let error = expect_err(ready(kernel.mount(Box::new(consumer))));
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
fn missing_required_dependency_fails_mount_while_optional_missing_is_allowed() {
    let kernel = Kernel::new();
    let required = TestPlugin::new(
        descriptor("test.requires", "1.0.0").require(REQUIRED),
        |_context| Ok(()),
    );
    let error = expect_err(ready(kernel.mount(Box::new(required))));
    expect_code(&error, KernelErrorCode::DependencyUnavailable);
    assert_eq!(
        kernel.plugin_state(plugin_id("test.requires")),
        Some(PluginState::Failed)
    );

    let optional = TestPlugin::new(
        descriptor("test.optional", "1.0.0")
            .optional_require(OPTIONAL)
            .provide(PROVIDED),
        |context| {
            let _handle = context.register(PROVIDED, Arc::new(11))?;
            Ok(())
        },
    );
    let handle = expect_ok(ready(kernel.mount(Box::new(optional))));
    assert_eq!(handle.state(), PluginState::Active);
    assert_eq!(
        expect_ok(kernel.resolve(PROVIDED)).value(),
        &11,
        "optional dependency must not block activation"
    );
}

#[test]
fn unload_revokes_services_and_a_second_unload_is_idempotent() {
    let kernel = Kernel::new();
    let id = plugin_id("test.unload");
    let handle = expect_ok(ready(kernel.mount(service_plugin(
        "test.unload",
        "1.0.0",
        21,
    ))));
    assert_eq!(
        handle.generation(),
        kernel
            .plugin_handle(id)
            .map(|h| h.generation())
            .unwrap_or_else(|| panic!("plugin handle should exist"))
    );

    let issued = expect_ok(kernel.resolve(PROVIDED));
    assert_eq!(issued.value(), &21);

    let outcome = expect_ok(ready(kernel.unload(id)));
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

    let second = expect_ok(ready(kernel.unload(id)));
    assert!(second.is_none(), "second unload is idempotent");
    assert_eq!(kernel.plugin_state(id), None);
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
    let plugin = StoppingPlugin {
        descriptor: descriptor("test.stop", "1.0.0").provide(PROVIDED),
        scope: kernel.scope().clone(),
        stopped: Arc::clone(&stopped),
    };

    expect_ok(ready(kernel.mount(Box::new(plugin))));
    expect_ok(ready(kernel.unload(plugin_id("test.stop"))));
    assert!(stopped.load(Ordering::SeqCst));
}

#[test]
fn duplicate_plugin_id_is_rejected_while_the_first_is_mounted() {
    let kernel = Kernel::new();
    expect_ok(ready(kernel.mount(service_plugin(
        "test.duplicate",
        "1.0.0",
        1,
    ))));

    let duplicate = expect_err(ready(kernel.mount(service_plugin(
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
    let first = expect_ok(ready(kernel.mount(service_plugin(id.as_str(), "1.0.0", 1))));
    let old_generation = first.generation();
    let old_handle = expect_ok(kernel.resolve(PROVIDED));
    let old_leased = expect_ok(kernel.resolve_leased(PROVIDED));
    assert_eq!(old_leased.lease().active_lease_count(), 1);
    assert_eq!(old_handle.active_lease_count(), 1);
    let (old_leased_handle, old_lease) = old_leased.into_parts();
    assert_eq!(old_leased_handle.value(), &1);

    let mut reload = Box::pin(kernel.reload(service_plugin(id.as_str(), "2.0.0", 2)));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    poll_pending(reload.as_mut(), &mut context);

    let current = kernel
        .plugin_handle(id)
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
    let first = expect_ok(ready(kernel.mount(service_plugin(
        id.as_str(),
        "1.0.0",
        51,
    ))));
    let old_generation = first.generation();

    let failing = TestPlugin::new(
        descriptor(id.as_str(), "2.0.0").provide(RELOAD_FAILED),
        |context| {
            let _staged = context.register(RELOAD_FAILED, Arc::new(52))?;
            Err(KernelError::ServiceNotFound {
                service: "test.reload-failure",
                scope: context.scope_id(),
            })
        },
    );
    let error = expect_err(ready(kernel.reload(Box::new(failing))));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);

    let current = kernel
        .plugin_handle(id)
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
                    service: "cleanup.second",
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
    expect_ok(ready(kernel.mount(service_plugin(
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
