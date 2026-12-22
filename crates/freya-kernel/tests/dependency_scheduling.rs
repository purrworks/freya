//! Behavioural tests for dependency validation, pending scheduling, retries,
//! generation handling and provider-change policies.
//!
//! Every pending assertion is deterministic: the test polls a future with a
//! waker that counts wakes, changes the state that the future waits on, and
//! polls again. Nothing loops, sleeps or polls repeatedly.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::{
    Effect, Kernel, KernelError, KernelErrorCode, OperationKind, PendingReason, Plugin,
    PluginContext, PluginDescriptor, PluginFactory, PluginFuture, PluginId, PluginState,
    PluginVersion, ProviderReplacePolicy, ProviderUnavailablePolicy, ServiceKey,
};

const PROVIDER_A: ServiceKey<u32> = ServiceKey::new("test.dep.provider-a");
const PROVIDER_B: ServiceKey<u32> = ServiceKey::new("test.dep.provider-b");
const PROVIDER_C: ServiceKey<u32> = ServiceKey::new("test.dep.provider-c");
const TEXT_PROVIDER: ServiceKey<String> = ServiceKey::new("test.dep.provider-a");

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

fn expect_code(error: &KernelError, expected: KernelErrorCode) {
    assert_eq!(error.code(), expected, "unexpected error: {error}");
}

type LoadBody = dyn Fn(PluginContext) -> Result<(), KernelError> + Send + Sync;

/// A waker that only counts how often it was woken.
struct WakeCounter {
    wakes: Arc<AtomicUsize>,
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

fn counting_waker() -> (Waker, Arc<AtomicUsize>) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = Waker::from(Arc::new(WakeCounter {
        wakes: Arc::clone(&wakes),
    }));
    (waker, wakes)
}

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

/// Creates a factory that reports how many instances it created.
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

fn provider(name: impl Into<PluginId>, key: ServiceKey<u32>, value: u32) -> Arc<dyn PluginFactory> {
    let registered = key.clone();
    let (factory, _created) = factory(descriptor(name, "1.0.0").provide(key), move |context| {
        let _handle = context.register(registered.clone(), Arc::new(value))?;
        Ok(())
    });
    factory
}

fn poll_with<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker) -> Poll<F::Output> {
    let mut context = Context::from_waker(waker);
    future.as_mut().poll(&mut context)
}

/// Polls once and requires readiness, with an explicit description.
fn poll_ready<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker, what: &str) -> F::Output {
    match poll_with(future, waker) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("{what} returned Pending; the test expected readiness"),
    }
}

#[test]
fn a_plugin_that_provides_what_it_requires_is_rejected_before_it_loads() {
    let kernel = Kernel::new();
    let (factory, created) = factory(
        descriptor("test.self-dependency", "1.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_A),
        |_context| Ok(()),
    );

    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.mount(factory)),
        Waker::noop(),
        "a self-dependent mount",
    ));
    expect_code(&error, KernelErrorCode::SelfDependency);
    assert_eq!(
        created.load(Ordering::SeqCst),
        0,
        "a rejected declaration must not create a plugin instance"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.self-dependency")),
        Some(PluginState::Failed)
    );
}

#[test]
fn a_strong_cycle_is_rejected_with_the_full_plugin_and_service_path() {
    let kernel = Kernel::new();
    let (first, _first_created) = factory(
        descriptor("test.cycle-a", "1.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_B),
        |_context| Ok(()),
    );
    let (second, _second_created) = factory(
        descriptor("test.cycle-b", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |_context| Ok(()),
    );

    let mut first_mount = Box::pin(kernel.mount(first));
    assert!(matches!(
        poll_with(&mut first_mount, Waker::noop()),
        Poll::Pending
    ));

    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.mount(second)),
        Waker::noop(),
        "the closing mount of a cycle",
    ));
    expect_code(&error, KernelErrorCode::DependencyCycle);
    match &error {
        KernelError::DependencyCycle { plugin, path } => {
            assert_eq!(*plugin, plugin_id("test.cycle-b"));
            assert_eq!(path.len(), 3, "the path must close the loop: {path:?}");
            assert_eq!(path[0].plugin(), plugin_id("test.cycle-b"));
            assert_eq!(path[0].service(), PROVIDER_A.name());
            assert_eq!(path[1].plugin(), plugin_id("test.cycle-a"));
            assert_eq!(path[1].service(), PROVIDER_B.name());
            assert_eq!(path[2], path[0], "the last step closes the loop");
        }
        other => panic!("expected DEPENDENCY_CYCLE, got {other}"),
    }
}

#[test]
fn optional_injections_never_form_a_strong_cycle() {
    let kernel = Kernel::new();
    let (first, _created) = factory(
        descriptor("test.optional-a", "1.0.0")
            .provide(PROVIDER_A)
            .optional_require(PROVIDER_B),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    let (second, _created) = factory(
        descriptor("test.optional-b", "1.0.0")
            .provide(PROVIDER_B)
            .optional_require(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the first optional participant",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(second)),
        Waker::noop(),
        "the second optional participant",
    ));
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &1);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_provider_of_another_type_fails_immediately_instead_of_pending() {
    let kernel = Kernel::new();
    expect_ok(kernel.scope().register(PROVIDER_A, Arc::new(7)));

    let (consumer, created) = factory(
        descriptor("test.type-mismatch", "1.0.0").require(TEXT_PROVIDER),
        |_context| Ok(()),
    );
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "a type-mismatched mount",
    ));
    expect_code(&error, KernelErrorCode::ServiceTypeMismatch);
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn a_provider_hidden_by_scope_isolation_fails_immediately_instead_of_pending() {
    let kernel = Kernel::new();
    let (private_provider, _created) = factory(
        descriptor("test.private-provider", "1.0.0").optional_require(PROVIDER_A),
        |context| {
            let _handle = context.register_private(PROVIDER_A, Arc::new(3))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(private_provider)),
        Waker::noop(),
        "the private provider mount",
    ));

    let (consumer, created) = factory(
        descriptor("test.outside-consumer", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "a mount whose provider is outside the scope",
    ));
    expect_code(&error, KernelErrorCode::ServiceOutsideScope);
    assert_eq!(created.load(Ordering::SeqCst), 0);
}

#[test]
fn a_pending_candidate_does_not_satisfy_another_plugin() {
    let kernel = Kernel::new();
    let (blocked_provider, _created) = factory(
        descriptor("test.blocked-provider", "1.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_B),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    let mut blocked = Box::pin(kernel.mount(blocked_provider));
    assert!(matches!(
        poll_with(&mut blocked, Waker::noop()),
        Poll::Pending
    ));

    let (consumer, created) = factory(
        descriptor("test.blocked-consumer", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );
    let mut consumer_mount = Box::pin(kernel.mount(consumer));
    assert!(
        matches!(poll_with(&mut consumer_mount, Waker::noop()), Poll::Pending),
        "a candidate that has not published must not satisfy a dependency"
    );
    assert_eq!(created.load(Ordering::SeqCst), 0);

    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 2);
    let consumer = pending
        .iter()
        .find(|operation| operation.plugin() == plugin_id("test.blocked-consumer"))
        .unwrap_or_else(|| panic!("the consumer operation must be reported"));
    assert_eq!(consumer.kind(), OperationKind::Mount);
    assert_eq!(consumer.state(), PluginState::Pending);
    assert_eq!(consumer.missing().len(), 1);
    assert_eq!(consumer.missing()[0].service().name(), PROVIDER_A.name());
    assert_eq!(
        consumer.missing()[0].reason(),
        PendingReason::ProviderNotActive,
        "a declared but inactive provider is reported separately from an unknown one"
    );
}

#[test]
fn a_missing_required_dependency_pends_until_a_plugin_publishes_it() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.consumer", "1.0.0").require(PROVIDER_A),
        |context| {
            let _service = context.resolve(PROVIDER_A)?;
            Ok(())
        },
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert_eq!(
        kernel.plugin_state(plugin_id("test.consumer")),
        Some(PluginState::Pending)
    );
    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].missing()[0].reason(),
        PendingReason::ProviderNotMounted
    );

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.provider", PROVIDER_A, 11))),
        &waker,
        "the provider mount",
    ));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "publishing through a plugin must wake the waiting mount exactly once"
    );

    expect_ok(poll_ready(&mut mount, &waker, "the woken consumer mount"));
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(
        kernel.plugin_state(plugin_id("test.consumer")),
        Some(PluginState::Active)
    );
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn a_direct_scope_registration_wakes_a_pending_mount() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.host-consumer", "1.0.0").require(PROVIDER_B),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    let _registered = expect_ok(kernel.scope().register(PROVIDER_B, Arc::new(5)));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "a host registration must wake the waiter without polling"
    );

    expect_ok(poll_ready(&mut mount, &waker, "the host-woken mount"));
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

#[test]
fn repeated_polls_of_a_pending_mount_do_not_create_instances_or_duplicate_wakes() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.repoll", "1.0.0").require(PROVIDER_C),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    for _ in 0..8 {
        assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert_eq!(kernel.pending_operations().len(), 1);

    let _registered = expect_ok(kernel.scope().register(PROVIDER_C, Arc::new(9)));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "the waiter must be woken once regardless of how often it was polled"
    );
    expect_ok(poll_ready(&mut mount, &waker, "the re-polled mount"));
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

#[test]
fn every_required_dependency_must_be_ready_before_an_instance_is_created() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.multi", "1.0.0")
            .require(PROVIDER_A)
            .require(PROVIDER_B),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        &waker,
        "the first provider mount",
    ));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "one wake per observed change"
    );

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.b", PROVIDER_B, 2))),
        &waker,
        "the second provider mount",
    ));
    expect_ok(poll_ready(&mut mount, &waker, "the fully satisfied mount"));
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

#[test]
fn a_provider_that_vanishes_during_load_rolls_back_and_retries_with_a_new_instance() {
    let kernel = Kernel::new();
    let scope = kernel.scope().clone();
    let _registered = expect_ok(scope.register(PROVIDER_A, Arc::new(1)));
    let load_scope = scope.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let load_attempt = Arc::clone(&attempts);

    let (consumer, created) = factory(
        descriptor("test.dep-vanished", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        move |context| {
            let _staged = context.register(PROVIDER_B, Arc::new(2))?;
            if load_attempt.fetch_add(1, Ordering::SeqCst) == 0 {
                expect_ok(load_scope.unregister(PROVIDER_A));
            }
            Ok(())
        },
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(
        matches!(poll_with(&mut mount, &waker), Poll::Pending),
        "a dependency that disappeared during load must return the operation to pending"
    );
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "the first attempt did create an instance"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.dep-vanished")),
        Some(PluginState::Pending)
    );
    assert!(
        kernel.scope().resolve(PROVIDER_B).is_err(),
        "a rolled-back retry must publish nothing"
    );
    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].missing()[0].reason(),
        PendingReason::ProviderRevoked
    );

    let _restored = expect_ok(scope.register(PROVIDER_A, Arc::new(3)));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    expect_ok(poll_ready(&mut mount, &waker, "the retried mount"));
    assert_eq!(
        created.load(Ordering::SeqCst),
        2,
        "a retry must create a new instance instead of reloading the old one"
    );
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_load_error_fails_the_record_and_is_not_retried_automatically() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.load-error", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |context| {
            let _staged = context.register(PROVIDER_B, Arc::new(2))?;
            Err(KernelError::ServiceNotFound {
                service: "test.forced".into(),
                scope: context.scope_id(),
            })
        },
    );

    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(
        poll_with(&mut mount, Waker::noop()),
        Poll::Pending
    ));
    expect_ok(kernel.scope().register(PROVIDER_A, Arc::new(1)));
    let error = expect_err(poll_ready(&mut mount, Waker::noop(), "the failing mount"));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    assert_eq!(created.load(Ordering::SeqCst), 1);

    let settled = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "the settle pass after a load error",
    );
    assert!(settled.activated().is_empty());
    assert!(settled.failed().is_empty());
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "a load error must not be retried"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.load-error")),
        Some(PluginState::Failed)
    );
}

#[test]
fn a_reload_waits_for_its_new_dependency_while_the_old_generation_keeps_serving() {
    let kernel = Kernel::new();
    let id = plugin_id("test.reload-wait");
    let (first, _created) = factory(
        descriptor(id.as_str(), "1.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    let first = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the first generation",
    ));
    let old_generation = first.generation();

    let (second, second_created) = factory(
        descriptor(id.as_str(), "2.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_B),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(2))?;
            Ok(())
        },
    );
    let (waker, wakes) = counting_waker();
    let mut reload = Box::pin(kernel.reload(second));
    assert!(matches!(poll_with(&mut reload, &waker), Poll::Pending));
    assert_eq!(second_created.load(Ordering::SeqCst), 0);

    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("the old generation must stay active"));
    assert_eq!(current.generation(), old_generation);
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(
        expect_ok(kernel.resolve(PROVIDER_A)).value(),
        &1,
        "the old generation must keep serving while the reload waits"
    );

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.b", PROVIDER_B, 3))),
        &waker,
        "the provider mount that unblocks the reload",
    ));
    let outcome = expect_ok(poll_ready(&mut reload, &waker, "the unblocked reload"));
    assert_eq!(outcome.previous_generation(), old_generation);
    assert_eq!(second_created.load(Ordering::SeqCst), 1);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &2);
    assert!(wakes.load(Ordering::SeqCst) >= 1);
}

#[test]
fn a_second_pending_reload_is_rejected() {
    let kernel = Kernel::new();
    let id = plugin_id("test.double-reload");
    let (first, _created) = factory(
        descriptor(id.as_str(), "1.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the first generation",
    ));

    let (waiting, _created) = factory(
        descriptor(id.as_str(), "2.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_B),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(2))?;
            Ok(())
        },
    );
    let mut reload = Box::pin(kernel.reload(waiting));
    assert!(matches!(
        poll_with(&mut reload, Waker::noop()),
        Poll::Pending
    ));

    let (competing, _created) = factory(
        descriptor(id.as_str(), "3.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(3))?;
            Ok(())
        },
    );
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.reload(competing)),
        Waker::noop(),
        "the competing reload",
    ));
    expect_code(&error, KernelErrorCode::ReloadAlreadyPending);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &1);
}

#[test]
fn cancelling_a_pending_reload_keeps_the_old_generation_serving() {
    let kernel = Kernel::new();
    let id = plugin_id("test.cancel-reload");
    let (first, _created) = factory(
        descriptor(id.as_str(), "1.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    let first = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the first generation",
    ));

    let (waiting, _created) = factory(
        descriptor(id.as_str(), "2.0.0")
            .provide(PROVIDER_A)
            .require(PROVIDER_B),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(2))?;
            Ok(())
        },
    );
    let (waker, wakes) = counting_waker();
    let mut reload = Box::pin(kernel.reload(waiting));
    assert!(matches!(poll_with(&mut reload, &waker), Poll::Pending));

    assert!(
        kernel.cancel_pending(&id),
        "the pending reload must be cancellable"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let error = expect_err(poll_ready(&mut reload, &waker, "the cancelled reload"));
    expect_code(&error, KernelErrorCode::OperationCancelled);

    assert!(kernel.pending_operations().is_empty());
    let current = kernel
        .plugin_handle(&id)
        .unwrap_or_else(|| panic!("the old generation must stay active"));
    assert_eq!(current.generation(), first.generation());
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &1);
}

#[test]
fn provider_loss_cancels_a_pending_reload_before_parking_the_dependent() {
    let kernel = Kernel::new();
    let id = plugin_id("test.reload-provider-loss");
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    let (first, _created) = factory(
        descriptor(id.as_str(), "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the dependent mount",
    ));

    let (waiting, _created) = factory(
        descriptor(id.as_str(), "2.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_C),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(3))?;
            Ok(())
        },
    );
    let (waker, wakes) = counting_waker();
    let mut reload = Box::pin(kernel.reload(waiting));
    assert!(matches!(poll_with(&mut reload, &waker), Poll::Pending));
    let wakes_before_unload = wakes.load(Ordering::SeqCst);

    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.a"))),
        &waker,
        "the provider unload that also parks the dependent",
    ));
    assert!(
        wakes.load(Ordering::SeqCst) > wakes_before_unload,
        "superseding the pending reload must wake its waiter"
    );
    let error = expect_err(poll_ready(
        &mut reload,
        &waker,
        "the superseded reload after provider loss",
    ));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert_eq!(
        kernel.plugin_state(id),
        Some(PluginState::Pending),
        "the dependent itself should wait for its original provider"
    );
    assert_eq!(kernel.pending_operations().len(), 1);
}

#[test]
fn cancelling_a_pending_mount_returns_operation_cancelled_and_removes_the_record() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.cancel-mount", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));

    assert!(kernel.cancel_pending(plugin_id("test.cancel-mount")));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let error = expect_err(poll_ready(&mut mount, &waker, "the cancelled mount"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert_eq!(created.load(Ordering::SeqCst), 0);
    assert_eq!(kernel.plugin_state(plugin_id("test.cancel-mount")), None);
    assert!(kernel.pending_operations().is_empty());
    assert!(!kernel.cancel_pending(plugin_id("test.cancel-mount")));
}

#[test]
fn unloading_a_pending_mount_cancels_the_waiter() {
    let kernel = Kernel::new();
    let (consumer, _created) = factory(
        descriptor("test.unload-pending", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );

    let (waker, _wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));

    let outcome = expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.unload-pending"))),
        &waker,
        "the unload of a pending mount",
    ));
    assert!(
        outcome.is_some(),
        "the cancelled operation must be reported"
    );
    let error = expect_err(poll_ready(&mut mount, &waker, "the unloaded mount"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn shutdown_cancels_pending_operations_and_wakes_their_waiters() {
    let kernel = Kernel::new();
    let (consumer, _created) = factory(
        descriptor("test.shutdown-pending", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));

    let reports = poll_ready(&mut Box::pin(kernel.shutdown()), &waker, "the shutdown");
    assert!(reports.is_empty());
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "shutdown must wake waiters"
    );
    let error = expect_err(poll_ready(&mut mount, &waker, "the mount after shutdown"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn closing_the_provider_scope_cancels_pending_operations() {
    let kernel = Kernel::new();
    let (consumer, _created) = factory(
        descriptor("test.scope-close", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );

    let (waker, wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));

    kernel.scope().close();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let error = expect_err(poll_ready(
        &mut mount,
        &waker,
        "the mount after scope close",
    ));
    expect_code(&error, KernelErrorCode::OperationCancelled);
}

#[test]
fn a_compatible_replacement_is_kept_by_default() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.keep-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    let consumer_handle = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    let (replacement, _created) = factory(
        descriptor("test.a", "2.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(7))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.reload(replacement)),
        Waker::noop(),
        "the provider reload",
    ));

    let current = kernel
        .plugin_handle(plugin_id("test.keep-consumer"))
        .unwrap_or_else(|| panic!("the consumer must stay active"));
    assert_eq!(
        current.generation(),
        consumer_handle.generation(),
        "a compatible replacement must not restart a keeping dependent"
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &7);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_restart_policy_restarts_the_dependent_once_per_replacement() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.restart-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    let consumer_handle = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    let (replacement, _created) = factory(
        descriptor("test.a", "2.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(7))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.reload(replacement)),
        Waker::noop(),
        "the provider reload",
    ));

    let current = kernel
        .plugin_handle(plugin_id("test.restart-consumer"))
        .unwrap_or_else(|| panic!("the restarted consumer must stay active"));
    assert!(current.generation() > consumer_handle.generation());
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(consumer_created.load(Ordering::SeqCst), 2);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_missing_provider_pends_the_dependent_and_a_new_provider_reactivates_it() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.pending-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);

    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.a"))),
        Waker::noop(),
        "the provider unload",
    ));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.pending-consumer")),
        Some(PluginState::Pending)
    );
    assert!(
        kernel.scope().resolve(PROVIDER_B).is_err(),
        "a pending dependent must revoke its published services"
    );
    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind(), OperationKind::Restart);
    assert_eq!(
        pending[0].missing()[0].reason(),
        PendingReason::ProviderRevoked
    );

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 4))),
        Waker::noop(),
        "the replacement provider mount",
    ));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.pending-consumer")),
        Some(PluginState::Active),
        "a returning provider must reactivate the pending dependent"
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 2);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_missing_provider_deactivates_the_dependent_when_the_descriptor_asks_for_it() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.deactivate-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A)
            .on_provider_unavailable(ProviderUnavailablePolicy::Deactivate),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.a"))),
        Waker::noop(),
        "the provider unload",
    ));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.deactivate-consumer")),
        Some(PluginState::Failed)
    );
    assert!(kernel.pending_operations().is_empty());
    assert!(kernel.scope().resolve(PROVIDER_B).is_err());

    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 4))),
        Waker::noop(),
        "the replacement provider mount",
    ));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.deactivate-consumer")),
        Some(PluginState::Failed),
        "a deactivated dependent must not recover automatically"
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
    assert!(kernel.scope().resolve(PROVIDER_B).is_err());
}

#[test]
fn an_optional_provider_change_never_restarts_or_pends_the_dependent() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.optional-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .optional_require(PROVIDER_A)
            .on_provider_replace(ProviderReplacePolicy::Restart)
            .on_provider_unavailable(ProviderUnavailablePolicy::Deactivate),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the optional provider mount",
    ));
    let consumer_handle = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    let (replacement, _created) = factory(
        descriptor("test.a", "2.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(7))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.reload(replacement)),
        Waker::noop(),
        "the optional provider reload",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.a"))),
        Waker::noop(),
        "the optional provider unload",
    ));

    let current = kernel
        .plugin_handle(plugin_id("test.optional-consumer"))
        .unwrap_or_else(|| panic!("the consumer must stay active"));
    assert_eq!(current.generation(), consumer_handle.generation());
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_dependent_with_two_missing_providers_is_revoked_once() {
    let kernel = Kernel::new();
    let cleaned = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&cleaned);
    let (consumer, _created) = factory(
        descriptor("test.two-providers", "1.0.0")
            .provide(PROVIDER_C)
            .require(PROVIDER_A)
            .require(PROVIDER_B),
        move |context| {
            let cleanup = Arc::clone(&flag);
            context.effect_group().add(Effect::new(
                "test.two-provider-cleanup",
                || {},
                move || {
                    let cleanup = Arc::clone(&cleanup);
                    Box::pin(async move {
                        cleanup.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                },
            ))?;
            let _handle = context.register(PROVIDER_C, Arc::new(3))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.a", PROVIDER_A, 1))),
        Waker::noop(),
        "the first provider mount",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.b", PROVIDER_B, 2))),
        Waker::noop(),
        "the second provider mount",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.a"))),
        Waker::noop(),
        "the first provider unload",
    ));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.b"))),
        Waker::noop(),
        "the second provider unload",
    ));

    assert_eq!(
        cleaned.load(Ordering::SeqCst),
        1,
        "the dependent must be revoked exactly once for both missing providers"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.two-providers")),
        Some(PluginState::Pending)
    );
    assert_eq!(kernel.pending_operations().len(), 1);
}

#[test]
fn settle_pending_drives_a_restart_after_a_direct_host_registration() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.host-recovery", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    let _registered = expect_ok(kernel.scope().register(PROVIDER_A, Arc::new(1)));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    expect_ok(kernel.scope().unregister(PROVIDER_A));
    let waiting = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "the settle pass after the provider vanished",
    );
    assert_eq!(waiting.pending().len(), 1);
    assert!(kernel.scope().resolve(PROVIDER_B).is_err());

    let _restored = expect_ok(kernel.scope().register(PROVIDER_A, Arc::new(4)));
    let settled = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "the settle pass after the provider returned",
    );
    assert_eq!(settled.activated().len(), 1);
    assert!(settled.pending().is_empty());
    assert_eq!(consumer_created.load(Ordering::SeqCst), 2);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &2);
}

#[test]
fn a_restart_uses_the_newest_provider_state_instead_of_queueing() {
    let kernel = Kernel::new();
    let (consumer, consumer_created) = factory(
        descriptor("test.merged-restart", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(2))?;
            Ok(())
        },
    );
    let scope = kernel.scope().clone();
    let _registered = expect_ok(scope.register(PROVIDER_A, Arc::new(1)));
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer)),
        Waker::noop(),
        "the consumer mount",
    ));

    let _replaced = expect_ok(scope.replace(PROVIDER_A, Arc::new(5)));
    let _replaced_again = expect_ok(scope.replace(PROVIDER_A, Arc::new(6)));
    assert_eq!(
        consumer_created.load(Ordering::SeqCst),
        1,
        "a bare service change does not restart anything until the kernel settles"
    );

    let settled = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "the settle pass after two replacements",
    );
    assert_eq!(settled.activated().len(), 1);
    assert_eq!(
        consumer_created.load(Ordering::SeqCst),
        2,
        "two replacements must collapse into one restart"
    );
    assert!(settled.pending().is_empty());
}

#[test]
fn a_settle_pass_leaves_a_missing_dependency_pending() {
    let kernel = Kernel::new();
    let (consumer, created) = factory(
        descriptor("test.settle-pending", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );
    let mut mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(
        poll_with(&mut mount, Waker::noop()),
        Poll::Pending
    ));

    let settled = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "a settle pass with a missing dependency",
    );
    assert_eq!(settled.pending().len(), 1);
    assert_eq!(created.load(Ordering::SeqCst), 0);
}

#[test]
fn a_superseded_activation_cannot_publish_after_it_was_unloaded() {
    let kernel = Kernel::new();
    let _registered = expect_ok(kernel.scope().register(PROVIDER_A, Arc::new(1)));
    let gate: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
    let load_gate = Arc::clone(&gate);

    struct GatedPlugin {
        descriptor: PluginDescriptor,
        gate: Arc<Mutex<Option<Waker>>>,
    }

    /// A load gate that suspends once and completes on the next poll, so a
    /// test can cancel the operation while the load future is alive.
    struct GatedLoad {
        gate: Arc<Mutex<Option<Waker>>>,
        suspended: bool,
    }

    impl Future for GatedLoad {
        type Output = ();

        fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
            let this = self.get_mut();
            if this.suspended {
                return Poll::Ready(());
            }
            this.suspended = true;
            lock(&this.gate).replace(context.waker().clone());
            Poll::Pending
        }
    }

    impl Plugin for GatedPlugin {
        fn descriptor(&self) -> &PluginDescriptor {
            &self.descriptor
        }

        fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
            let gate = Arc::clone(&self.gate);
            Box::pin(async move {
                let _staged = context.register(PROVIDER_B, Arc::new(2))?;
                GatedLoad {
                    gate,
                    suspended: false,
                }
                .await;
                Ok(())
            })
        }
    }

    struct GatedFactory {
        descriptor: PluginDescriptor,
        gate: Arc<Mutex<Option<Waker>>>,
    }

    impl PluginFactory for GatedFactory {
        fn descriptor(&self) -> &PluginDescriptor {
            &self.descriptor
        }

        fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
            Ok(Box::new(GatedPlugin {
                descriptor: self.descriptor.clone(),
                gate: Arc::clone(&self.gate),
            }))
        }
    }

    let descriptor = descriptor("test.gated", "1.0.0")
        .provide(PROVIDER_B)
        .require(PROVIDER_A);
    let factory: Arc<dyn PluginFactory> = Arc::new(GatedFactory {
        descriptor,
        gate: load_gate,
    });

    let (waker, _wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(factory));
    assert!(matches!(poll_with(&mut mount, &waker), Poll::Pending));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.gated")),
        Some(PluginState::Loading)
    );

    let cancelled = expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.gated"))),
        &waker,
        "the unload of a loading plugin",
    ));
    assert!(cancelled.is_some());

    let gate_waker = match lock(&gate).take() {
        Some(waker) => waker,
        None => panic!("the gated load must have registered its waker"),
    };
    gate_waker.wake();
    let error = expect_err(poll_ready(&mut mount, &waker, "the late load completion"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert!(
        kernel.scope().resolve(PROVIDER_B).is_err(),
        "a late load completion must not publish"
    );
    assert_eq!(kernel.plugin_state(plugin_id("test.gated")), None);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[test]
fn a_registration_racing_with_the_first_poll_cannot_lose_the_wake() {
    let kernel = Kernel::new();
    let scope = kernel.scope().clone();
    let (consumer, created) = factory(
        descriptor("test.racing", "1.0.0").require(PROVIDER_A),
        |_context| Ok(()),
    );

    let (waker, _wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(consumer));
    let registrar = std::thread::spawn(move || scope.register(PROVIDER_A, Arc::new(3)));
    let first = poll_with(&mut mount, &waker);
    match registrar.join() {
        Ok(_registered) => {}
        Err(payload) => std::panic::resume_unwind(payload),
    }

    match first {
        Poll::Ready(result) => {
            expect_ok(result);
        }
        Poll::Pending => {
            expect_ok(poll_ready(
                &mut mount,
                &waker,
                "the mount after the racing registration",
            ));
        }
    }
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_A)).value(), &3);
}

#[test]
fn a_reload_candidate_cannot_satisfy_another_plugin_before_it_publishes() {
    let kernel = Kernel::new();
    let id = plugin_id("test.candidate-provider");
    let (first, _created) = factory(
        descriptor(id.as_str(), "1.0.0").provide(PROVIDER_A),
        |context| {
            let _handle = context.register(PROVIDER_A, Arc::new(1))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(first)),
        Waker::noop(),
        "the first provider generation",
    ));

    let (consumer, consumer_created) = factory(
        descriptor("test.candidate-consumer", "1.0.0").require(PROVIDER_B),
        |_context| Ok(()),
    );
    let (waker, _wakes) = counting_waker();
    let mut consumer_mount = Box::pin(kernel.mount(consumer));
    assert!(matches!(
        poll_with(&mut consumer_mount, &waker),
        Poll::Pending
    ));
    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].missing()[0].reason(),
        PendingReason::ProviderNotMounted,
        "no plugin declares the service yet"
    );

    let (second, _created) = factory(
        descriptor(id.as_str(), "2.0.0")
            .provide(PROVIDER_A)
            .provide(PROVIDER_B)
            .require(PROVIDER_C),
        |context| {
            let _a = context.register(PROVIDER_A, Arc::new(2))?;
            let _b = context.register(PROVIDER_B, Arc::new(3))?;
            Ok(())
        },
    );
    let mut reload = Box::pin(kernel.reload(second));
    assert!(matches!(poll_with(&mut reload, &waker), Poll::Pending));

    let pending = kernel.pending_operations();
    assert_eq!(pending.len(), 2, "the reload and the consumer both wait");
    assert_eq!(
        kernel.plugin_state(plugin_id("test.candidate-consumer")),
        Some(PluginState::Pending),
        "a candidate's provides must not satisfy another plugin before it publishes"
    );
    let consumer_pending = pending
        .iter()
        .find(|operation| operation.plugin() == plugin_id("test.candidate-consumer"))
        .unwrap_or_else(|| panic!("the consumer operation must be reported"));
    assert_eq!(
        consumer_pending.missing()[0].reason(),
        PendingReason::ProviderNotActive
    );
    assert_eq!(consumer_created.load(Ordering::SeqCst), 0);

    let _registered = expect_ok(kernel.scope().register(PROVIDER_C, Arc::new(4)));
    expect_ok(poll_ready(&mut reload, &waker, "the unblocked reload"));
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &3);
    expect_ok(poll_ready(
        &mut consumer_mount,
        &waker,
        "the consumer mount",
    ));
    assert_eq!(consumer_created.load(Ordering::SeqCst), 1);
}

#[test]
fn a_failed_reload_keeps_the_last_good_factory_for_later_dependency_restarts() {
    let kernel = Kernel::new();
    let (consumer_v1, consumer_v1_created) = factory(
        descriptor("test.restore-consumer", "1.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        |context| {
            let _handle = context.register(PROVIDER_B, Arc::new(10))?;
            Ok(())
        },
    );
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider("test.restore-provider", PROVIDER_A, 1))),
        Waker::noop(),
        "the provider mount",
    ));
    let mounted = expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(consumer_v1)),
        Waker::noop(),
        "the consumer mount",
    ));
    assert_eq!(mounted.version().as_str(), "1.0.0");
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &10);
    assert_eq!(consumer_v1_created.load(Ordering::SeqCst), 1);

    let (failing_v2, failing_created) = factory(
        descriptor("test.restore-consumer", "2.0.0")
            .provide(PROVIDER_B)
            .require(PROVIDER_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        |context| {
            Err(KernelError::ServiceNotFound {
                service: "test.restore.failure".into(),
                scope: context.scope_id(),
            })
        },
    );
    let error = expect_err(poll_ready(
        &mut Box::pin(kernel.reload(failing_v2)),
        Waker::noop(),
        "the failing reload",
    ));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    assert_eq!(failing_created.load(Ordering::SeqCst), 1);
    let current = kernel
        .plugin_handle(plugin_id("test.restore-consumer"))
        .unwrap_or_else(|| panic!("the old consumer activation must remain active"));
    assert_eq!(current.version().as_str(), "1.0.0");
    assert_eq!(current.generation(), mounted.generation());
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &10);

    // Removing the provider pends the consumer and drains its old activation.
    expect_ok(poll_ready(
        &mut Box::pin(kernel.unload(plugin_id("test.restore-provider"))),
        Waker::noop(),
        "the provider unload",
    ));
    assert_eq!(
        kernel.plugin_state(plugin_id("test.restore-consumer")),
        Some(PluginState::Pending)
    );
    // Re-mounting a compatible provider restarts the consumer with the last
    // known good factory and descriptor, never the failed replacement.
    let provider_v2 = provider("test.restore-provider", PROVIDER_A, 7);
    expect_ok(poll_ready(
        &mut Box::pin(kernel.mount(provider_v2)),
        Waker::noop(),
        "the replacement provider mount",
    ));
    let report = poll_ready(
        &mut Box::pin(kernel.settle_pending()),
        Waker::noop(),
        "the dependency settle",
    );
    assert!(
        report.failed().is_empty(),
        "settle failures: {:?}",
        report.failed()
    );
    let restarted = kernel
        .plugin_handle(plugin_id("test.restore-consumer"))
        .unwrap_or_else(|| panic!("the consumer must restart after the provider returns"));
    assert_eq!(restarted.state(), PluginState::Active);
    assert_eq!(restarted.version().as_str(), "1.0.0");
    assert!(restarted.generation() > mounted.generation());
    assert_eq!(expect_ok(kernel.resolve(PROVIDER_B)).value(), &10);
    assert_eq!(consumer_v1_created.load(Ordering::SeqCst), 2);
    assert_eq!(
        failing_created.load(Ordering::SeqCst),
        1,
        "the failed replacement factory must not be reused for a restart"
    );
}
