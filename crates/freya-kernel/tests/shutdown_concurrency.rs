//! Deterministic shutdown, settle and scope-close concurrency.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::{
    Cancellation, Effect, EventKey, Kernel, KernelError, KernelErrorCode, Plugin, PluginContext,
    PluginDescriptor, PluginFactory, PluginFuture, PluginId, PluginState, PluginVersion,
    ProviderReplacePolicy, ScopeVisibility, ServiceKey,
};

const SERVICE_A: ServiceKey<u32> = ServiceKey::new("test.shutdown.a");
const SERVICE_B: ServiceKey<u32> = ServiceKey::new("test.shutdown.b");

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

fn expect_code(error: &KernelError, expected: KernelErrorCode) {
    assert_eq!(error.code(), expected, "unexpected error: {error}");
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct WakeCounter {
    count: Arc<AtomicUsize>,
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

fn counting_waker() -> (Waker, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let waker = Waker::from(Arc::new(WakeCounter {
        count: Arc::clone(&count),
    }));
    (waker, count)
}

fn poll_with<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker) -> Poll<F::Output> {
    let mut context = Context::from_waker(waker);
    future.as_mut().poll(&mut context)
}

fn poll_pending<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker, what: &str) {
    match poll_with(future, waker) {
        Poll::Pending => {}
        Poll::Ready(_) => panic!("{what} completed before the test allowed it"),
    }
}

fn poll_ready<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker, what: &str) -> F::Output {
    match poll_with(future, waker) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("{what} stayed pending; the test expected completion"),
    }
}

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    poll_ready(&mut future, Waker::noop(), "the future")
}

#[derive(Default)]
struct GateState {
    open: bool,
    waker: Option<Waker>,
}

struct Gate {
    state: Mutex<GateState>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState::default()),
        })
    }

    fn wait(self: &Arc<Self>) -> GateWait {
        GateWait(Arc::clone(self))
    }

    fn open(&self) {
        let waker = {
            let mut state = lock(&self.state);
            state.open = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct GateWait(Arc<Gate>);

impl Future for GateWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.0.state);
        if state.open {
            return Poll::Ready(());
        }
        state.waker = Some(context.waker().clone());
        if state.open {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

type LoadFuture = Pin<Box<dyn Future<Output = Result<(), KernelError>> + Send>>;
type StopFuture = Pin<Box<dyn Future<Output = Result<(), KernelError>> + Send>>;
type LoadBody = dyn Fn(PluginContext) -> LoadFuture + Send + Sync;
type StopBody = dyn Fn() -> StopFuture + Send + Sync;

struct AsyncPlugin {
    descriptor: PluginDescriptor,
    load_body: Arc<LoadBody>,
    stop_body: Option<Arc<StopBody>>,
}

impl Plugin for AsyncPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        (self.load_body)(context)
    }

    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        match &self.stop_body {
            Some(stop) => stop(),
            None => Box::pin(async { Ok(()) }),
        }
    }
}

struct AsyncFactory {
    descriptor: PluginDescriptor,
    load_body: Arc<LoadBody>,
    stop_body: Option<Arc<StopBody>>,
}

impl PluginFactory for AsyncFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(AsyncPlugin {
            descriptor: self.descriptor.clone(),
            load_body: Arc::clone(&self.load_body),
            stop_body: self.stop_body.as_ref().map(Arc::clone),
        }))
    }
}

fn async_factory<L>(descriptor: PluginDescriptor, load_body: L) -> Arc<dyn PluginFactory>
where
    L: Fn(PluginContext) -> LoadFuture + Send + Sync + 'static,
{
    Arc::new(AsyncFactory {
        descriptor,
        load_body: Arc::new(load_body),
        stop_body: None,
    })
}

fn async_factory_with_stop<L, S>(
    descriptor: PluginDescriptor,
    load_body: L,
    stop_body: Option<S>,
) -> Arc<dyn PluginFactory>
where
    L: Fn(PluginContext) -> LoadFuture + Send + Sync + 'static,
    S: Fn() -> StopFuture + Send + Sync + 'static,
{
    Arc::new(AsyncFactory {
        descriptor,
        load_body: Arc::new(load_body),
        stop_body: stop_body.map(|stop| Arc::new(stop) as Arc<StopBody>),
    })
}

fn service_factory(
    name: &'static str,
    version: &'static str,
    value: u32,
) -> Arc<dyn PluginFactory> {
    async_factory(
        descriptor(name, version).provide(SERVICE_A),
        move |context| {
            Box::pin(async move {
                let _handle = context.register(SERVICE_A, Arc::new(value))?;
                Ok(())
            })
        },
    )
}

fn cleanup_factory(
    name: &'static str,
    value: u32,
    cleanups: Arc<AtomicUsize>,
) -> Arc<dyn PluginFactory> {
    async_factory(
        descriptor(name, "1.0.0").provide(SERVICE_A),
        move |context| {
            let cleanups = Arc::clone(&cleanups);
            Box::pin(async move {
                context.effect_group().add(Effect::new(
                    "shutdown-cleanup",
                    || {},
                    move || {
                        let cleanups = Arc::clone(&cleanups);
                        Box::pin(async move {
                            cleanups.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                    },
                ))?;
                let _handle = context.register(SERVICE_A, Arc::new(value))?;
                Ok(())
            })
        },
    )
}

fn gated_stop_factory(name: &'static str, gate: Arc<Gate>) -> Arc<dyn PluginFactory> {
    async_factory_with_stop(
        descriptor(name, "1.0.0").provide(SERVICE_A),
        move |context| {
            Box::pin(async move {
                let _handle = context.register(SERVICE_A, Arc::new(1))?;
                Ok(())
            })
        },
        Some(move || -> StopFuture {
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                gate.wait().await;
                Ok(())
            })
        }),
    )
}

#[test]
fn shutdown_rejects_new_mounts_and_emits_once_it_has_started() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let event = EventKey::notify("test.shutdown.event");
    expect_ok(ready(kernel.mount(gated_stop_factory(
        "test.shutdown-stop",
        Arc::clone(&gate),
    ))));
    let root = kernel.scope().id();
    assert_eq!(
        expect_ok(ready(kernel.emit(event.clone(), root, Arc::new(1_u32)))).invoked(),
        0
    );

    let mut shutdown = Box::pin(kernel.shutdown());
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut shutdown, &waker, "the shutdown");

    let mount_error = expect_err(ready(kernel.mount(service_factory(
        "test.shutdown-late-mount",
        "1.0.0",
        2,
    ))));
    expect_code(&mount_error, KernelErrorCode::ScopeClosed);
    let emit_error = expect_err(ready(kernel.emit(event, root, Arc::new(3_u32))));
    expect_code(&emit_error, KernelErrorCode::ScopeClosed);

    gate.open();
    let reports = poll_ready(&mut shutdown, &waker, "the shutdown");
    assert_eq!(reports.len(), 1);
    assert!(kernel.scope().is_closed());
}

#[test]
fn a_second_shutdown_does_not_report_completion_while_the_first_is_stopping() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    expect_ok(ready(kernel.mount(gated_stop_factory(
        "test.shutdown-second",
        Arc::clone(&gate),
    ))));

    let (waker, _wakes) = counting_waker();
    let mut first = Box::pin(kernel.shutdown());
    let mut second = Box::pin(kernel.shutdown());
    poll_pending(&mut first, &waker, "the first shutdown");
    poll_pending(&mut second, &waker, "the second shutdown");
    assert!(
        !kernel.scope().is_closed(),
        "shutdown must not report completion while a stop hook still runs"
    );

    gate.open();
    let first_reports = poll_ready(&mut first, &waker, "the first shutdown");
    assert_eq!(first_reports.len(), 1);
    assert!(kernel.scope().is_closed());
    let second_reports = poll_ready(&mut second, &waker, "the second shutdown");
    assert!(
        second_reports.is_empty(),
        "the second call returns empty only after the first completed"
    );
}

#[test]
fn a_cancelled_shutdown_leaves_the_pending_drain_for_drain_pending() {
    let kernel = Kernel::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    expect_ok(ready(kernel.mount(cleanup_factory(
        "test.shutdown-cancel-drain",
        1,
        Arc::clone(&cleanups),
    ))));
    let (_handle, lease) = expect_ok(kernel.resolve_leased(SERVICE_A)).into_parts();

    let cancellation = Cancellation::new();
    let mut shutdown = Box::pin(kernel.shutdown_with_cancellation(&cancellation));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut shutdown, &waker, "the shutdown drain");
    cancellation.cancel();

    let error = expect_err(poll_ready(&mut shutdown, &waker, "the cancelled shutdown"));
    expect_code(&error, KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled { active_leases, .. } => assert_eq!(*active_leases, 1),
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }
    assert_eq!(kernel.pending_drain_count(), 1);
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    assert!(!kernel.scope().is_closed());

    drop(lease);
    let reports = ready(kernel.drain_pending());
    assert_eq!(reports.len(), 1);
    assert!(reports[0].is_clean(), "{:?}", reports[0]);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(kernel.pending_drain_count(), 0);

    let reports = ready(kernel.shutdown());
    assert!(reports.is_empty());
    assert!(kernel.scope().is_closed());
    assert!(!kernel.diagnostics().dropped_without_shutdown());
}

#[test]
fn a_cancelled_shutdown_can_be_resumed_by_another_shutdown_call() {
    let kernel = Kernel::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    expect_ok(ready(kernel.mount(cleanup_factory(
        "test.shutdown-resume",
        2,
        Arc::clone(&cleanups),
    ))));
    let (_handle, lease) = expect_ok(kernel.resolve_leased(SERVICE_A)).into_parts();

    let cancellation = Cancellation::new();
    let mut shutdown = Box::pin(kernel.shutdown_with_cancellation(&cancellation));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut shutdown, &waker, "the shutdown drain");
    cancellation.cancel();
    expect_code(
        &expect_err(poll_ready(&mut shutdown, &waker, "the cancelled shutdown")),
        KernelErrorCode::DrainCancelled,
    );
    assert_eq!(kernel.pending_drain_count(), 1);

    drop(lease);
    let reports = ready(kernel.shutdown());
    assert_eq!(reports.len(), 1);
    match reports[0].report() {
        Some(report) => assert!(report.is_clean(), "{report:?}"),
        None => panic!("the resumed shutdown must report the drained activation"),
    }
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert!(kernel.scope().is_closed());
}

#[test]
fn a_load_that_finishes_after_shutdown_started_can_only_roll_back() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let load_gate = Arc::clone(&gate);
    let load_cleanups = Arc::clone(&cleanups);
    let factory = async_factory(
        descriptor("test.shutdown-late-load", "1.0.0").provide(SERVICE_A),
        move |context| {
            let gate = Arc::clone(&load_gate);
            let cleanups = Arc::clone(&load_cleanups);
            Box::pin(async move {
                context.effect_group().add(Effect::new(
                    "late-load-cleanup",
                    || {},
                    move || {
                        let cleanups = Arc::clone(&cleanups);
                        Box::pin(async move {
                            cleanups.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                    },
                ))?;
                let _handle = context.register(SERVICE_A, Arc::new(1))?;
                gate.wait().await;
                Ok(())
            })
        },
    );

    let (waker, _wakes) = counting_waker();
    let mut mount = Box::pin(kernel.mount(factory));
    poll_pending(&mut mount, &waker, "the gated mount");

    let reports = ready(kernel.shutdown());
    assert!(reports.is_empty());
    assert!(kernel.scope().is_closed());

    gate.open();
    let error = expect_err(poll_ready(&mut mount, &waker, "the late load mount"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(
        kernel.plugin_state(plugin_id("test.shutdown-late-load")),
        None
    );
    expect_code(
        &expect_err(kernel.resolve(SERVICE_A)),
        KernelErrorCode::ScopeClosed,
    );
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn two_settle_calls_drive_one_gated_restart_without_duplicating_it() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let creates = Arc::new(AtomicUsize::new(0));
    let dependent_id = plugin_id("test.settle-restart");

    expect_ok(ready(kernel.mount(service_factory(
        "test.settle-provider",
        "1.0.0",
        1,
    ))));

    let factory_creates = Arc::clone(&creates);
    let factory_gate = Arc::clone(&gate);
    let dependent = async_factory(
        descriptor("test.settle-restart", "1.0.0")
            .provide(SERVICE_B)
            .require(SERVICE_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        move |context| {
            let attempt = factory_creates.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&factory_gate);
            Box::pin(async move {
                let _handle = context.register(SERVICE_B, Arc::new(attempt as u32))?;
                if attempt > 1 {
                    gate.wait().await;
                }
                Ok(())
            })
        },
    );
    expect_ok(ready(kernel.mount(dependent)));
    assert_eq!(creates.load(Ordering::SeqCst), 1);

    expect_ok(kernel.scope().replace(SERVICE_A, Arc::new(2)));

    let (waker, _wakes) = counting_waker();
    let mut first = Box::pin(kernel.settle_pending());
    poll_pending(&mut first, &waker, "the first settle");

    let second = ready(kernel.settle_pending());
    assert!(
        second.activated().is_empty(),
        "the second settle must not start a second restart"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 2);

    gate.open();
    let report = poll_ready(&mut first, &waker, "the first settle");
    assert_eq!(report.activated().len(), 1);
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    assert_eq!(expect_ok(kernel.resolve(SERVICE_B)).value(), &2);
    assert_eq!(kernel.plugin_state(dependent_id), Some(PluginState::Active));
}

#[test]
fn closing_a_target_scope_cancels_a_reload_that_is_still_loading() {
    let kernel = Kernel::new();
    let target = expect_ok(kernel.scope().create_child(ScopeVisibility::Isolated));
    let id = plugin_id("test.scope-close-reload");
    let gate = Gate::new();
    let creates = Arc::new(AtomicUsize::new(0));
    let factory_creates = Arc::clone(&creates);
    let factory_gate = Arc::clone(&gate);
    let factory = async_factory(
        descriptor("test.scope-close-reload", "1.0.0").provide(SERVICE_A),
        move |context| {
            let attempt = factory_creates.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&factory_gate);
            Box::pin(async move {
                let _handle = context.register(SERVICE_A, Arc::new(attempt as u32))?;
                if attempt > 1 {
                    gate.wait().await;
                }
                Ok(())
            })
        },
    );
    expect_ok(ready(kernel.mount_in(target.id(), factory.clone())));

    let (waker, _wakes) = counting_waker();
    let mut reload = Box::pin(kernel.reload_in(target.id(), factory));
    poll_pending(&mut reload, &waker, "the gated reload");

    target.close();
    gate.open();
    let error = expect_err(poll_ready(&mut reload, &waker, "the reload after close"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert_eq!(kernel.plugin_state_in(target.id(), &id), None);
    assert!(kernel.pending_operations().is_empty());

    let reports = ready(kernel.drain_pending());
    assert!(!reports.is_empty());
    assert_eq!(kernel.pending_drain_count(), 0);
    assert_eq!(kernel.plugin_state_in(target.id(), &id), None);
}

#[test]
fn drain_pending_cancellation_keeps_the_group_for_a_later_resume() {
    let kernel = Kernel::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let id = plugin_id("test.drain-pending-cancel");
    expect_ok(ready(kernel.mount(cleanup_factory(
        "test.drain-pending-cancel",
        3,
        Arc::clone(&cleanups),
    ))));
    let (_handle, lease) = expect_ok(kernel.resolve_leased(SERVICE_A)).into_parts();

    let unload_cancellation = Cancellation::new();
    let mut unload = Box::pin(kernel.unload_with_cancellation(&id, Some(&unload_cancellation)));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut unload, &waker, "the unload drain");
    unload_cancellation.cancel();
    expect_code(
        &expect_err(poll_ready(&mut unload, &waker, "the cancelled unload")),
        KernelErrorCode::DrainCancelled,
    );
    assert_eq!(kernel.pending_drain_count(), 1);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = expect_err(ready(kernel.drain_pending_with_cancellation(&cancellation)));
    expect_code(&error, KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled { active_leases, .. } => assert_eq!(*active_leases, 1),
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }
    assert_eq!(kernel.pending_drain_count(), 1);
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);

    drop(lease);
    let reports = ready(kernel.drain_pending());
    assert_eq!(reports.len(), 1);
    assert!(reports[0].is_clean(), "{:?}", reports[0]);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(kernel.pending_drain_count(), 0);
}

#[test]
fn dropping_a_shutdown_future_restores_the_work_for_a_later_call() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    expect_ok(ready(kernel.mount(gated_stop_factory(
        "test.shutdown-dropped",
        Arc::clone(&gate),
    ))));

    let (waker, _wakes) = counting_waker();
    let mut first = Box::pin(kernel.shutdown());
    poll_pending(&mut first, &waker, "the first shutdown");
    drop(first);
    assert!(!kernel.scope().is_closed());

    gate.open();
    let reports = ready(kernel.shutdown());
    assert_eq!(reports.len(), 1);
    assert!(kernel.scope().is_closed());
}

#[test]
fn dropping_a_drain_pending_future_restores_the_remaining_groups() {
    let kernel = Kernel::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let id = plugin_id("test.drain-pending-dropped");
    expect_ok(ready(kernel.mount(cleanup_factory(
        "test.drain-pending-dropped",
        4,
        Arc::clone(&cleanups),
    ))));
    let (_handle, lease) = expect_ok(kernel.resolve_leased(SERVICE_A)).into_parts();

    let cancellation = Cancellation::new();
    let mut unload = Box::pin(kernel.unload_with_cancellation(&id, Some(&cancellation)));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut unload, &waker, "the unload drain");
    cancellation.cancel();
    expect_code(
        &expect_err(poll_ready(&mut unload, &waker, "the cancelled unload")),
        KernelErrorCode::DrainCancelled,
    );
    assert_eq!(kernel.pending_drain_count(), 1);

    let mut drain = Box::pin(kernel.drain_pending());
    poll_pending(&mut drain, &waker, "the pending drain");
    drop(drain);
    assert_eq!(
        kernel.pending_drain_count(),
        1,
        "dropping the recovery future must restore the group it took"
    );

    drop(lease);
    let reports = ready(kernel.drain_pending());
    assert_eq!(reports.len(), 1);
    assert!(reports[0].is_clean(), "{:?}", reports[0]);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(kernel.pending_drain_count(), 0);
}

#[test]
fn dropping_a_settle_future_returns_its_operation_to_pending() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let creates = Arc::new(AtomicUsize::new(0));

    expect_ok(ready(kernel.mount(service_factory(
        "test.settle-dropped-provider",
        "1.0.0",
        1,
    ))));

    let factory_creates = Arc::clone(&creates);
    let factory_gate = Arc::clone(&gate);
    let dependent = async_factory(
        descriptor("test.settle-dropped", "1.0.0")
            .provide(SERVICE_B)
            .require(SERVICE_A)
            .on_provider_replace(ProviderReplacePolicy::Restart),
        move |context| {
            let attempt = factory_creates.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&factory_gate);
            Box::pin(async move {
                let _handle = context.register(SERVICE_B, Arc::new(2))?;
                if attempt > 1 {
                    gate.wait().await;
                }
                Ok(())
            })
        },
    );
    expect_ok(ready(kernel.mount(dependent)));

    expect_ok(kernel.scope().replace(SERVICE_A, Arc::new(2)));
    let (waker, _wakes) = counting_waker();
    let mut first = Box::pin(kernel.settle_pending());
    poll_pending(&mut first, &waker, "the first settle");
    drop(first);

    gate.open();
    let report = ready(kernel.settle_pending());
    assert_eq!(report.activated().len(), 1);
    assert_eq!(expect_ok(kernel.resolve(SERVICE_B)).value(), &2);
    assert_eq!(creates.load(Ordering::SeqCst), 3);
}

#[test]
fn shutdown_cancels_a_reload_that_is_still_loading() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let creates = Arc::new(AtomicUsize::new(0));
    let id = plugin_id("test.shutdown-reload");

    let factory_creates = Arc::clone(&creates);
    let factory_gate = Arc::clone(&gate);
    let factory = async_factory(
        descriptor("test.shutdown-reload", "1.0.0").provide(SERVICE_A),
        move |context| {
            let attempt = factory_creates.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&factory_gate);
            Box::pin(async move {
                let _handle = context.register(SERVICE_A, Arc::new(attempt as u32))?;
                if attempt > 1 {
                    gate.wait().await;
                }
                Ok(())
            })
        },
    );
    expect_ok(ready(kernel.mount(factory.clone())));

    let (waker, _wakes) = counting_waker();
    let mut reload = Box::pin(kernel.reload(factory));
    poll_pending(&mut reload, &waker, "the gated reload");

    let reports = ready(kernel.shutdown());
    assert_eq!(reports.len(), 1);
    assert!(kernel.scope().is_closed());

    gate.open();
    let error = expect_err(poll_ready(&mut reload, &waker, "the reload after shutdown"));
    expect_code(&error, KernelErrorCode::OperationCancelled);
    assert_eq!(kernel.plugin_state(&id), None);
    assert!(kernel.pending_operations().is_empty());
}

#[test]
fn a_shutdown_cancelled_during_stop_retries_the_same_instance() {
    let kernel = Kernel::new();
    let gate = Gate::new();
    let stops = Arc::new(AtomicUsize::new(0));
    let stop_gate = Arc::clone(&gate);
    let stop_count = Arc::clone(&stops);
    let factory = async_factory_with_stop(
        descriptor("test.shutdown-stop-cancel", "1.0.0").provide(SERVICE_A),
        move |context| {
            Box::pin(async move {
                let _handle = context.register(SERVICE_A, Arc::new(1))?;
                Ok(())
            })
        },
        Some(move || -> StopFuture {
            stop_count.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&stop_gate);
            Box::pin(async move {
                gate.wait().await;
                Ok(())
            })
        }),
    );
    expect_ok(ready(kernel.mount(factory)));

    let cancellation = Cancellation::new();
    let mut shutdown = Box::pin(kernel.shutdown_with_cancellation(&cancellation));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut shutdown, &waker, "the gated stop");
    cancellation.cancel();
    let error = expect_err(poll_ready(&mut shutdown, &waker, "the cancelled stop"));
    expect_code(&error, KernelErrorCode::DrainCancelled);
    match &error {
        KernelError::DrainCancelled { active_leases, .. } => assert_eq!(*active_leases, 0),
        other => panic!("expected DRAIN_CANCELLED, got {other}"),
    }
    assert_eq!(stops.load(Ordering::SeqCst), 1);

    gate.open();
    let reports = ready(kernel.shutdown());
    assert_eq!(reports.len(), 1);
    assert_eq!(
        stops.load(Ordering::SeqCst),
        2,
        "the resumed shutdown must run the interrupted stop hook again"
    );
    assert!(kernel.scope().is_closed());
}
