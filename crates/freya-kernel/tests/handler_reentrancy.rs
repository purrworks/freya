//! Reentrant handler lifecycle: a handler requests its own owner's unload
//! without waiting on the lease it still holds.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use freya_kernel::{
    Effect, EventEnvelope, EventHandlerContext, EventKey, Kernel, KernelError, KernelErrorCode,
    NotifyHandlerFuture, Plugin, PluginContext, PluginDescriptor, PluginFuture, PluginId,
    PluginVersion, ServiceKey, SubscriptionScope,
};

const SERVICE: ServiceKey<u32> = ServiceKey::new("test.reentrant.service");

fn plugin_id(name: &'static str) -> PluginId {
    PluginId::new(name)
}

fn descriptor(name: &'static str) -> PluginDescriptor {
    PluginDescriptor::new(plugin_id(name), PluginVersion::new("1.0.0"))
}

fn expect_ok<T>(result: Result<T, KernelError>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("expected success, got {error}"),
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

struct ReentrantPlugin {
    descriptor: PluginDescriptor,
    event: EventKey<u32>,
    target: SubscriptionScope,
    request_accepted: Arc<AtomicBool>,
    cleaned: Arc<AtomicBool>,
}

impl Plugin for ReentrantPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        let event = self.event.clone();
        let target = self.target;
        let request_accepted = Arc::clone(&self.request_accepted);
        let cleaned = Arc::clone(&self.cleaned);
        Box::pin(async move {
            context.effect_group().add(Effect::new(
                "reentrant-cleanup",
                || {},
                move || {
                    let cleaned = Arc::clone(&cleaned);
                    Box::pin(async move {
                        cleaned.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                },
            ))?;
            let _service = context.register(SERVICE, Arc::new(7))?;
            let _subscription =
                context.subscribe_notify_in(event, target, move |_envelope, handler| {
                    let request_accepted = Arc::clone(&request_accepted);
                    request_handler(handler, request_accepted)
                })?;
            Ok(())
        })
    }
}

fn request_handler(
    handler: EventHandlerContext,
    request_accepted: Arc<AtomicBool>,
) -> NotifyHandlerFuture {
    let accepted = handler.request_owner_unload();
    request_accepted.store(accepted, Ordering::SeqCst);
    Box::pin(async { Ok(()) })
}

struct ReentrantFactory {
    descriptor: PluginDescriptor,
    event: EventKey<u32>,
    target: SubscriptionScope,
    request_accepted: Arc<AtomicBool>,
    cleaned: Arc<AtomicBool>,
}

impl freya_kernel::PluginFactory for ReentrantFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(ReentrantPlugin {
            descriptor: self.descriptor.clone(),
            event: self.event.clone(),
            target: self.target,
            request_accepted: Arc::clone(&self.request_accepted),
            cleaned: Arc::clone(&self.cleaned),
        }))
    }
}

#[test]
fn a_handler_requests_its_owner_unload_without_waiting_on_its_own_lease() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let id = plugin_id("test.reentrant");
    let event = EventKey::notify("test.reentrant.event");
    let request_accepted = Arc::new(AtomicBool::new(false));
    let cleaned = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(ReentrantFactory {
        descriptor: descriptor("test.reentrant").provide(SERVICE),
        event: event.clone(),
        target: SubscriptionScope::Exact(root),
        request_accepted: Arc::clone(&request_accepted),
        cleaned: Arc::clone(&cleaned),
    });
    expect_ok(ready(kernel.mount(factory)));

    let host_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&host_hits);
    let _host = expect_ok(kernel.subscribe_notify(
        event.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, _context| {
            let hits = Arc::clone(&hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        },
    ));

    let report = expect_ok(ready(kernel.emit(event, root, Arc::new(1_u32))));
    assert_eq!(report.invoked(), 2);
    assert_eq!(host_hits.load(Ordering::SeqCst), 1);
    assert!(
        request_accepted.load(Ordering::SeqCst),
        "a live activation handler must be able to queue its owner unload"
    );
    assert!(
        cleaned.load(Ordering::SeqCst),
        "the deferred unload must drain the cleanup after the handler returns"
    );
    assert_eq!(kernel.plugin_state(&id), None);
    expect_code(
        &match kernel.scope().resolve(SERVICE) {
            Ok(_) => panic!("the unloaded service must no longer resolve"),
            Err(error) => error,
        },
        KernelErrorCode::ServiceNotFound,
    );
    assert!(kernel.pending_operations().is_empty());
    assert_eq!(kernel.event_diagnostics().active_handlers(), 0);
}

#[test]
fn a_host_handler_cannot_request_an_owner_unload() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let event = EventKey::notify("test.reentrant.host");
    let accepted = Arc::new(AtomicBool::new(true));

    let flag = Arc::clone(&accepted);
    let _subscription = expect_ok(kernel.subscribe_notify(
        event.clone(),
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context| {
            flag.store(context.request_owner_unload(), Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        },
    ));

    expect_ok(ready(kernel.emit(event, root, Arc::new(1_u32))));
    assert!(
        !accepted.load(Ordering::SeqCst),
        "a host handler has no owning activation to unload"
    );
}
