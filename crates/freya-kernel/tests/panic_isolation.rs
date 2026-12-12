//! Panic isolation for plugin callbacks and event handlers.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    Effect, EventKey, EventSpec, Kernel, KernelError, KernelErrorCode, ObserverErrorPolicy,
    PanicStage, Plugin, PluginContext, PluginDescriptor, PluginFactory, PluginFuture, PluginId,
    PluginState, PluginVersion, ServiceKey, SubscriptionScope,
};

const SERVICE: ServiceKey<u32> = ServiceKey::new("test.panic.service");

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

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("future returned Pending; this test expected readiness"),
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

fn factory<F>(descriptor: PluginDescriptor, load_body: F) -> Arc<dyn PluginFactory>
where
    F: Fn(PluginContext) -> Result<(), KernelError> + Send + Sync + 'static,
{
    Arc::new(TestFactory {
        descriptor,
        load_body: Arc::new(load_body),
    })
}

fn service_factory(
    name: &'static str,
    version: &'static str,
    value: u32,
) -> Arc<dyn PluginFactory> {
    factory(descriptor(name, version).provide(SERVICE), move |context| {
        let _handle = context.register(SERVICE, Arc::new(value))?;
        Ok(())
    })
}

fn panic_source(error: &KernelError) -> &KernelError {
    match error {
        KernelError::PluginLoadFailed { source, .. } => source,
        other => panic!("expected PLUGIN_LOAD_FAILED, got {other}"),
    }
}

struct PanickingFactory {
    descriptor: PluginDescriptor,
}

impl PluginFactory for PanickingFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        panic!("create-secret-payload")
    }
}

#[test]
fn a_panicking_factory_fails_the_mount_without_publishing_and_does_not_leak_the_payload() {
    let kernel = Kernel::new();
    let factory = Arc::new(PanickingFactory {
        descriptor: descriptor("test.panic-create", "1.0.0").provide(SERVICE),
    });

    let error = expect_err(ready(kernel.mount(factory)));
    expect_code(&error, KernelErrorCode::PluginPanicked);
    match &error {
        KernelError::PluginPanicked { stage, .. } => assert_eq!(*stage, PanicStage::Create),
        other => panic!("expected PLUGIN_PANICKED, got {other}"),
    }
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains("create-secret-payload"),
        "the panic payload leaked into the error: {rendered}"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.panic-create")),
        Some(PluginState::Failed)
    );
    expect_code(
        &expect_err(kernel.scope().resolve(SERVICE)),
        KernelErrorCode::ServiceNotFound,
    );
}

#[test]
fn a_panicking_load_rolls_back_and_marks_the_plugin_failed() {
    let kernel = Kernel::new();
    let cleaned = Arc::new(AtomicBool::new(false));
    let cleanup_flag = Arc::clone(&cleaned);
    let plugin = factory(
        descriptor("test.panic-load", "1.0.0").provide(SERVICE),
        move |context| {
            let flag = Arc::clone(&cleanup_flag);
            context.effect_group().add(Effect::new(
                "panic-load-cleanup",
                || {},
                move || {
                    let flag = Arc::clone(&flag);
                    Box::pin(async move {
                        flag.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                },
            ))?;
            let _handle = context.register(SERVICE, Arc::new(1))?;
            panic!("load-secret-payload")
        },
    );

    let error = expect_err(ready(kernel.mount(plugin)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    let source = panic_source(&error);
    expect_code(source, KernelErrorCode::PluginPanicked);
    match source {
        KernelError::PluginPanicked { stage, .. } => assert_eq!(*stage, PanicStage::Load),
        other => panic!("expected PLUGIN_PANICKED, got {other}"),
    }
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains("load-secret-payload"),
        "the panic payload leaked into the error: {rendered}"
    );
    assert!(cleaned.load(Ordering::SeqCst), "rollback must run cleanup");
    assert_eq!(
        kernel.plugin_state(plugin_id("test.panic-load")),
        Some(PluginState::Failed)
    );
    expect_code(
        &expect_err(kernel.scope().resolve(SERVICE)),
        KernelErrorCode::ServiceNotFound,
    );
}

struct ImmediatePanicPlugin {
    descriptor: PluginDescriptor,
}

impl Plugin for ImmediatePanicPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, _context: PluginContext) -> PluginFuture<'a> {
        panic!("immediate-load-secret")
    }
}

struct ImmediatePanicFactory {
    descriptor: PluginDescriptor,
}

impl PluginFactory for ImmediatePanicFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(ImmediatePanicPlugin {
            descriptor: self.descriptor.clone(),
        }))
    }
}

#[test]
fn a_panic_before_the_load_future_is_returned_is_isolated_too() {
    let kernel = Kernel::new();
    let factory = Arc::new(ImmediatePanicFactory {
        descriptor: descriptor("test.immediate-panic", "1.0.0").provide(SERVICE),
    });

    let error = expect_err(ready(kernel.mount(factory)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    expect_code(panic_source(&error), KernelErrorCode::PluginPanicked);
    assert_eq!(
        kernel.plugin_state(plugin_id("test.immediate-panic")),
        Some(PluginState::Failed)
    );
}

#[test]
fn a_panicking_reload_keeps_the_previous_generation_active() {
    let kernel = Kernel::new();
    let id = plugin_id("test.panic-reload");
    let first = expect_ok(ready(kernel.mount(service_factory(
        "test.panic-reload",
        "1.0.0",
        1,
    ))));
    let old_generation = first.generation();

    let reload_factory = factory(
        descriptor("test.panic-reload", "2.0.0").provide(SERVICE),
        |context| {
            let _handle = context.register(SERVICE, Arc::new(2))?;
            panic!("reload-secret-payload")
        },
    );
    let error = expect_err(ready(kernel.reload(reload_factory)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    expect_code(panic_source(&error), KernelErrorCode::PluginPanicked);

    let current = match kernel.plugin_handle(&id) {
        Some(handle) => handle,
        None => panic!("the old generation must remain active"),
    };
    assert_eq!(current.state(), PluginState::Active);
    assert_eq!(current.generation(), old_generation);
    assert_eq!(expect_ok(kernel.resolve(SERVICE)).value(), &1);
}

struct StopPanicPlugin {
    descriptor: PluginDescriptor,
    cleaned: Arc<AtomicBool>,
}

impl Plugin for StopPanicPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        let cleaned = Arc::clone(&self.cleaned);
        Box::pin(async move {
            context.effect_group().add(Effect::new(
                "stop-panic-cleanup",
                || {},
                move || {
                    let cleaned = Arc::clone(&cleaned);
                    Box::pin(async move {
                        cleaned.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                },
            ))?;
            let _handle = context.register(SERVICE, Arc::new(3))?;
            Ok(())
        })
    }

    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        Box::pin(async { panic!("stop-secret-payload") })
    }
}

struct StopPanicFactory {
    descriptor: PluginDescriptor,
    cleaned: Arc<AtomicBool>,
}

impl PluginFactory for StopPanicFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(StopPanicPlugin {
            descriptor: self.descriptor.clone(),
            cleaned: Arc::clone(&self.cleaned),
        }))
    }
}

#[test]
fn a_panicking_stop_hook_is_recorded_and_the_drain_still_runs() {
    let kernel = Kernel::new();
    let id = plugin_id("test.panic-stop");
    let cleaned = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(StopPanicFactory {
        descriptor: descriptor("test.panic-stop", "1.0.0").provide(SERVICE),
        cleaned: Arc::clone(&cleaned),
    });
    expect_ok(ready(kernel.mount(factory)));

    let outcome = match expect_ok(ready(kernel.unload(&id))) {
        Some(outcome) => outcome,
        None => panic!("the unload must report the activation"),
    };
    let report = match outcome.report() {
        Some(report) => report,
        None => panic!("the activation owned effects and must have a report"),
    };
    assert_eq!(report.failures().len(), 1);
    expect_code(&report.failures()[0], KernelErrorCode::PluginPanicked);
    match &report.failures()[0] {
        KernelError::PluginPanicked { stage, .. } => assert_eq!(*stage, PanicStage::Stop),
        other => panic!("expected PLUGIN_PANICKED, got {other}"),
    }
    assert!(
        cleaned.load(Ordering::SeqCst),
        "a panicking stop hook must not skip effect cleanup"
    );
    assert_eq!(kernel.plugin_state(&id), None);
}

fn notify_panic() -> freya_kernel::NotifyHandlerFuture {
    Box::pin(async move { panic!("notify-secret-payload") })
}

#[test]
fn a_panicking_notify_handler_is_collected_and_the_chain_continues() {
    let kernel = Kernel::new();
    let key = EventKey::notify("test.panic.notify-collect");
    let root = kernel.scope().id();
    let second_hits = Arc::new(AtomicUsize::new(0));

    let _first = expect_ok(kernel.subscribe_notify(
        key.clone(),
        SubscriptionScope::Exact(root),
        |_envelope, _context| notify_panic(),
    ));
    let hits = Arc::clone(&second_hits);
    let second = expect_ok(kernel.subscribe_notify(
        key.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope, _context| {
            let hits = Arc::clone(&hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        },
    ));

    let report = expect_ok(ready(kernel.emit(key, root, Arc::new(1_u32))));
    assert_eq!(report.invoked(), 2);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    assert_eq!(report.failures().len(), 1);
    expect_code(&report.failures()[0], KernelErrorCode::EventHandlerPanicked);
    let rendered = format!("{:?}", report.failures()[0]);
    assert!(
        !rendered.contains("notify-secret-payload"),
        "the panic payload leaked into the failure: {rendered}"
    );
    assert_eq!(second.active_handler_count(), 0);
}

#[test]
fn a_panicking_notify_handler_respects_fail_fast() {
    let kernel = Kernel::new();
    let key = EventKey::new(
        "test.panic.notify-fail-fast",
        EventSpec::notify().with_observer_error(ObserverErrorPolicy::FailFast),
    );
    let root = kernel.scope().id();
    let second_hits = Arc::new(AtomicUsize::new(0));

    let _first = expect_ok(kernel.subscribe_notify(
        key.clone(),
        SubscriptionScope::Exact(root),
        |_envelope, _context| notify_panic(),
    ));
    let hits = Arc::clone(&second_hits);
    let _second = expect_ok(kernel.subscribe_notify(
        key.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope, _context| {
            let hits = Arc::clone(&hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        },
    ));

    let report = expect_ok(ready(kernel.emit(key, root, Arc::new(1_u32))));
    assert_eq!(report.invoked(), 1);
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    assert_eq!(report.failures().len(), 1);
    expect_code(&report.failures()[0], KernelErrorCode::EventHandlerPanicked);
}

#[test]
fn a_panicking_transform_handler_stops_the_chain_and_fails_closed() {
    let kernel = Kernel::new();
    let key = EventKey::transform("test.panic.transform");
    let root = kernel.scope().id();
    let second_hits = Arc::new(AtomicUsize::new(0));

    let _first = expect_ok(kernel.subscribe_transform(
        key.clone(),
        SubscriptionScope::Exact(root),
        |_envelope, _context| Box::pin(async move { panic!("transform-secret-payload") }),
    ));
    let hits = Arc::clone(&second_hits);
    let second = expect_ok(kernel.subscribe_transform(
        key.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope, _context| {
            let hits = Arc::clone(&hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(2_u32))
            })
        },
    ));

    let error = expect_err(ready(kernel.emit(key, root, Arc::new(1_u32))));
    expect_code(&error, KernelErrorCode::EventHandlerPanicked);
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    assert_eq!(second.active_handler_count(), 0);
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("transform-secret-payload"));
}

#[test]
fn a_panicking_interceptor_stops_the_path_and_fails_closed() {
    let kernel = Kernel::new();
    let key = EventKey::intercept("test.panic.intercept");
    let root = kernel.scope().id();
    let second_hits = Arc::new(AtomicUsize::new(0));

    let _first = expect_ok(kernel.subscribe_intercept(
        key.clone(),
        SubscriptionScope::Exact(root),
        |_envelope, _context| Box::pin(async move { panic!("intercept-secret-payload") }),
    ));
    let hits = Arc::clone(&second_hits);
    let second = expect_ok(kernel.subscribe_intercept(
        key.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope, _context| {
            let hits = Arc::clone(&hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(freya_kernel::InterceptDecision::Continue(Arc::new(2_u32)))
            })
        },
    ));

    let error = expect_err(ready(kernel.emit(key, root, Arc::new(1_u32))));
    expect_code(&error, KernelErrorCode::EventHandlerPanicked);
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    assert_eq!(second.active_handler_count(), 0);
}
