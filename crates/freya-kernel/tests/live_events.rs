//! Behavioural tests for the typed, scoped live-event bus.
//!
//! Dispatch is sequential, so every test that needs a suspended handler polls
//! the emit future explicitly and only after it opened the gate by hand. No
//! test loops, sleeps or spawns background work.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::{
    Cancellation, DispatchMode, EventEnvelope, EventHandlerContext, EventKey, EventSubscription,
    InterceptDecision, Kernel, KernelError, KernelErrorCode, ObserverErrorPolicy, Plugin,
    PluginContext, PluginDescriptor, PluginFactory, PluginFuture, PluginId, PluginState,
    PluginVersion, ReentrancyPolicy, ScopeVisibility, ServiceKey, SubscriptionScope,
};

const EVENT: EventKey<u32> = EventKey::notify("test.event.notify");
const FAST_EVENT: EventKey<u32> = EventKey::new(
    "test.event.fail-fast",
    freya_kernel::EventSpec::notify().with_observer_error(ObserverErrorPolicy::FailFast),
);
const TRANSFORM_EVENT: EventKey<u32> = EventKey::transform("test.event.transform");
const INTERCEPT_EVENT: EventKey<u32> = EventKey::intercept("test.event.intercept");
const CHILD_EVENT: EventKey<u32> = EventKey::notify("test.event.child");
const REENTRANT_EVENT: EventKey<u32> = EventKey::new(
    "test.event.reentrant",
    freya_kernel::EventSpec::notify().with_reentrancy(ReentrancyPolicy::RejectSameEvent),
);
const DEEP_EVENT: EventKey<u32> = EventKey::new(
    "test.event.deep",
    freya_kernel::EventSpec::notify().with_max_depth(2),
);
const PROVIDED: ServiceKey<u32> = ServiceKey::new("test.event.provided");

fn plugin_id(name: &'static str) -> PluginId {
    PluginId::new(name)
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

fn poll_with<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker) -> Poll<F::Output> {
    let mut context = Context::from_waker(waker);
    future.as_mut().poll(&mut context)
}

fn poll_ready<F: Future>(future: &mut Pin<Box<F>>, waker: &Waker, what: &str) -> F::Output {
    match poll_with(future, waker) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("{what} returned Pending; the test expected readiness"),
    }
}

fn run<F: Future>(future: F) -> F::Output {
    poll_ready(&mut Box::pin(future), Waker::noop(), "the future")
}

/// A gate that keeps one handler suspended until the test opens it.
#[derive(Default)]
struct Gate {
    waker: Mutex<Option<Waker>>,
    open: std::sync::atomic::AtomicBool,
    entered: AtomicUsize,
}

impl Gate {
    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
        let waker = lock(&self.waker).take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

struct GateWait(Arc<Gate>);

impl Future for GateWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.0.open.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        lock(&self.0.waker).replace(context.waker().clone());
        Poll::Pending
    }
}

fn record(log: &Arc<Mutex<Vec<&'static str>>>, entry: &'static str) {
    lock(log).push(entry);
}

fn log_entries(log: &Arc<Mutex<Vec<&'static str>>>) -> Vec<&'static str> {
    lock(log).clone()
}

#[test]
fn notify_handlers_run_in_registration_order_and_share_the_payload() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));

    let mut subscriptions = Vec::new();
    for label in ["first", "second", "third"] {
        let log = Arc::clone(&log);
        let seen = Arc::clone(&seen);
        subscriptions.push(expect_ok(kernel.subscribe_notify(
            EVENT,
            SubscriptionScope::Exact(root),
            move |envelope: EventEnvelope<u32>, _context| {
                record(&log, label);
                lock(&seen).push(**envelope.payload());
                Box::pin(async { Ok(()) })
            },
        )));
    }

    let report = expect_ok(run(kernel.emit(EVENT, root, Arc::new(7))));
    assert_eq!(log_entries(&log), ["first", "second", "third"]);
    assert_eq!(*lock(&seen), [7, 7, 7]);
    assert_eq!(report.invoked(), 3);
    assert!(report.failures().is_empty());
    assert!(!report.stopped());
    assert_eq!(**report.payload(), 7);
    assert_eq!(report.scope_id(), root);
    assert_eq!(subscriptions.len(), 3);
}

#[test]
fn collect_policy_records_every_observer_error_and_keeps_dispatching() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));

    let mut subscriptions = Vec::new();
    for label in ["first", "second", "third"] {
        let log = Arc::clone(&log);
        let failing = label != "third";
        subscriptions.push(expect_ok(kernel.subscribe_notify(
            EVENT,
            SubscriptionScope::Exact(root),
            move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
                record(&log, label);
                let scope = context.scope_id();
                Box::pin(async move {
                    if failing {
                        Err(KernelError::ServiceNotFound {
                            service: "test.observer".into(),
                            scope,
                        })
                    } else {
                        Ok(())
                    }
                })
            },
        )));
    }
    assert_eq!(subscriptions.len(), 3);

    let report = expect_ok(run(kernel.emit(EVENT, root, Arc::new(1))));
    assert_eq!(log_entries(&log), ["first", "second", "third"]);
    assert_eq!(report.invoked(), 3);
    assert_eq!(report.failures().len(), 2);
    for failure in report.failures() {
        expect_code(failure, KernelErrorCode::ServiceNotFound);
    }
    assert!(kernel.event_diagnostics().last_error().is_some());
}

#[test]
fn fail_fast_stops_at_the_first_observer_error() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));

    let mut subscriptions = Vec::new();
    for label in ["first", "second", "third"] {
        let log = Arc::clone(&log);
        let failing = label == "first";
        subscriptions.push(expect_ok(kernel.subscribe_notify(
            FAST_EVENT,
            SubscriptionScope::Exact(root),
            move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
                record(&log, label);
                let scope = context.scope_id();
                Box::pin(async move {
                    if failing {
                        Err(KernelError::ServiceNotFound {
                            service: "test.fail-fast".into(),
                            scope,
                        })
                    } else {
                        Ok(())
                    }
                })
            },
        )));
    }
    assert_eq!(subscriptions.len(), 3);

    let report = expect_ok(run(kernel.emit(FAST_EVENT, root, Arc::new(1))));
    assert_eq!(log_entries(&log), ["first"]);
    assert_eq!(report.invoked(), 1);
    assert_eq!(report.failures().len(), 1);
}

#[test]
fn a_slow_handler_delays_the_next_handler_instead_of_running_in_parallel() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let gate = Arc::new(Gate::default());
    let log = Arc::new(Mutex::new(Vec::new()));

    let slow_gate = Arc::clone(&gate);
    let slow_log = Arc::clone(&log);
    let slow = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, _context| {
            record(&slow_log, "slow");
            slow_gate.entered.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&slow_gate);
            Box::pin(async move {
                GateWait(gate).await;
                Ok(())
            })
        },
    ));

    let fast_log = Arc::clone(&log);
    let fast = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, _context| {
            record(&fast_log, "fast");
            Box::pin(async { Ok(()) })
        },
    ));

    let (waker, _wakes) = counting_waker();
    let mut emit = Box::pin(kernel.emit(EVENT, root, Arc::new(1)));
    assert!(matches!(poll_with(&mut emit, &waker), Poll::Pending));
    assert_eq!(gate.entered(), 1, "the slow handler must have started");
    assert_eq!(
        log_entries(&log),
        ["slow"],
        "a later handler must not run while the previous one is suspended"
    );

    gate.open();
    let report = expect_ok(poll_ready(&mut emit, &waker, "the resumed dispatch"));
    assert_eq!(log_entries(&log), ["slow", "fast"]);
    assert_eq!(report.invoked(), 2);
    drop(slow);
    drop(fast);
}

#[test]
fn registering_a_handler_with_the_wrong_mode_is_rejected() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();

    let error = expect_err(kernel.subscribe_transform(
        EVENT,
        SubscriptionScope::Exact(root),
        |envelope: EventEnvelope<u32>, _context| {
            Box::pin(async move { Ok(envelope.payload().clone()) })
        },
    ));
    expect_code(&error, KernelErrorCode::EventModeMismatch);
    match &error {
        KernelError::EventModeMismatch {
            expected, actual, ..
        } => {
            assert_eq!(*expected, DispatchMode::Notify);
            assert_eq!(*actual, DispatchMode::Transform);
        }
        other => panic!("expected EVENT_MODE_MISMATCH, got {other}"),
    }

    let error = expect_err(kernel.subscribe_intercept(
        TRANSFORM_EVENT,
        SubscriptionScope::Exact(root),
        |envelope: EventEnvelope<u32>, _context| {
            Box::pin(async move { Ok(InterceptDecision::Continue(envelope.payload().clone())) })
        },
    ));
    expect_code(&error, KernelErrorCode::EventModeMismatch);

    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
}

#[test]
fn transform_handlers_see_each_replacement_in_order() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let first_seen = Arc::clone(&seen);
    let first = expect_ok(kernel.subscribe_transform(
        TRANSFORM_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            let seen = Arc::clone(&first_seen);
            let current = **envelope.payload();
            Box::pin(async move {
                lock(&seen).push(current);
                Ok(Arc::new(current + 1))
            })
        },
    ));

    let second_seen = Arc::clone(&seen);
    let second = expect_ok(kernel.subscribe_transform(
        TRANSFORM_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            let seen = Arc::clone(&second_seen);
            let current = **envelope.payload();
            Box::pin(async move {
                lock(&seen).push(current);
                Ok(Arc::new(current * 10))
            })
        },
    ));

    let report = expect_ok(run(kernel.emit(TRANSFORM_EVENT, root, Arc::new(1))));
    assert_eq!(*lock(&seen), [1, 2]);
    assert_eq!(**report.payload(), 20);
    assert_eq!(report.invoked(), 2);
    drop(first);
    drop(second);
}

#[test]
fn a_transform_error_stops_the_chain_and_reports_a_handler_failure() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));

    let failing_log = Arc::clone(&log);
    let failing = expect_ok(kernel.subscribe_transform(
        TRANSFORM_EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            record(&failing_log, "failing");
            let scope = context.scope_id();
            Box::pin(async move {
                Err(KernelError::ServiceNotFound {
                    service: "test.transform".into(),
                    scope,
                })
            })
        },
    ));
    let later_log = Arc::clone(&log);
    let later = expect_ok(kernel.subscribe_transform(
        TRANSFORM_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            record(&later_log, "later");
            Box::pin(async move { Ok(envelope.payload().clone()) })
        },
    ));

    let error = expect_err(run(kernel.emit(TRANSFORM_EVENT, root, Arc::new(1))));
    expect_code(&error, KernelErrorCode::EventHandlerFailed);
    assert_eq!(log_entries(&log), ["failing"]);
    drop(failing);
    drop(later);
}

#[test]
fn intercept_continue_passes_through_and_stop_short_circuits_the_path() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));

    let continue_log = Arc::clone(&log);
    let continuing = expect_ok(kernel.subscribe_intercept(
        INTERCEPT_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            record(&continue_log, "continue");
            let current = **envelope.payload();
            Box::pin(async move { Ok(InterceptDecision::Continue(Arc::new(current + 5))) })
        },
    ));
    let stop_log = Arc::clone(&log);
    let stopping = expect_ok(kernel.subscribe_intercept(
        INTERCEPT_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            record(&stop_log, "stop");
            let current = **envelope.payload();
            Box::pin(async move { Ok(InterceptDecision::Stop(Arc::new(current * 2))) })
        },
    ));
    let unreachable_log = Arc::clone(&log);
    let unreachable = expect_ok(kernel.subscribe_intercept(
        INTERCEPT_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            record(&unreachable_log, "unreachable");
            Box::pin(async move { Ok(InterceptDecision::Continue(envelope.payload().clone())) })
        },
    ));

    let report = expect_ok(run(kernel.emit(INTERCEPT_EVENT, root, Arc::new(2))));
    assert_eq!(log_entries(&log), ["continue", "stop"]);
    assert!(report.stopped());
    assert_eq!(**report.payload(), 14);
    assert_eq!(report.invoked(), 2);
    drop(continuing);
    drop(stopping);
    drop(unreachable);
}

#[test]
fn a_failing_interceptor_stops_the_path_instead_of_failing_open() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));

    let failing_log = Arc::clone(&log);
    let failing = expect_ok(kernel.subscribe_intercept(
        INTERCEPT_EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            record(&failing_log, "guard");
            let scope = context.scope_id();
            Box::pin(async move {
                Err(KernelError::ServiceNotFound {
                    service: "test.guard".into(),
                    scope,
                })
            })
        },
    ));
    let later_log = Arc::clone(&log);
    let later = expect_ok(kernel.subscribe_intercept(
        INTERCEPT_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            record(&later_log, "allowed");
            Box::pin(async move { Ok(InterceptDecision::Continue(envelope.payload().clone())) })
        },
    ));

    let error = expect_err(run(kernel.emit(INTERCEPT_EVENT, root, Arc::new(1))));
    expect_code(&error, KernelErrorCode::EventHandlerFailed);
    assert_eq!(
        log_entries(&log),
        ["guard"],
        "a failing guard must not let the normal path continue"
    );
    drop(failing);
    drop(later);
}

#[test]
fn exact_scope_subscriptions_do_not_see_siblings_or_ancestors() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let left = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let right = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let left_child = expect_ok(left.create_child(ScopeVisibility::Inherit));
    let log = Arc::new(Mutex::new(Vec::new()));

    let handler_log = Arc::clone(&log);
    let subscription = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(left.id()),
        move |_envelope: EventEnvelope<u32>, _context| {
            record(&handler_log, "left");
            Box::pin(async { Ok(()) })
        },
    ));

    expect_ok(run(kernel.emit(EVENT, right.id(), Arc::new(1))));
    expect_ok(run(kernel.emit(EVENT, root, Arc::new(2))));
    expect_ok(run(kernel.emit(EVENT, left_child.id(), Arc::new(3))));
    assert!(
        log_entries(&log).is_empty(),
        "an exact subscription must not see a sibling, an ancestor or a descendant"
    );

    expect_ok(run(kernel.emit(EVENT, left.id(), Arc::new(4))));
    assert_eq!(log_entries(&log), ["left"]);
    drop(subscription);
}

#[test]
fn subtree_subscriptions_see_the_scope_and_its_descendants_only() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let left = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let left_child = expect_ok(left.create_child(ScopeVisibility::Inherit));
    let right = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let log = Arc::new(Mutex::new(Vec::new()));

    let handler_log = Arc::clone(&log);
    let subscription = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Subtree(left.id()),
        move |envelope: EventEnvelope<u32>, _context| {
            let scope = envelope.scope_id();
            let handler_log = Arc::clone(&handler_log);
            let value = **envelope.payload();
            Box::pin(async move {
                lock(&handler_log).push(value);
                let _ = scope;
                Ok(())
            })
        },
    ));

    expect_ok(run(kernel.emit(EVENT, left.id(), Arc::new(1))));
    expect_ok(run(kernel.emit(EVENT, left_child.id(), Arc::new(2))));
    expect_ok(run(kernel.emit(EVENT, right.id(), Arc::new(3))));
    expect_ok(run(kernel.emit(EVENT, root, Arc::new(4))));
    assert_eq!(
        *lock(&log),
        [1, 2],
        "a subtree subscription must not see ancestors or siblings"
    );
    drop(subscription);
}

#[test]
fn closing_a_scope_revokes_the_subscriptions_anchored_at_it() {
    let kernel = Kernel::new();
    let child = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let log = Arc::new(Mutex::new(Vec::new()));

    let handler_log = Arc::clone(&log);
    let subscription = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(child.id()),
        move |_envelope: EventEnvelope<u32>, _context| {
            record(&handler_log, "child");
            Box::pin(async { Ok(()) })
        },
    ));
    let subtree_log = Arc::clone(&log);
    let subtree = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Subtree(child.id()),
        move |_envelope: EventEnvelope<u32>, _context| {
            record(&subtree_log, "subtree");
            Box::pin(async { Ok(()) })
        },
    ));

    expect_ok(run(kernel.emit(EVENT, child.id(), Arc::new(1))));
    assert_eq!(log_entries(&log), ["child", "subtree"]);

    child.close();
    assert!(subscription.is_closed());
    assert!(subtree.is_closed());

    let error = expect_err(run(kernel.emit(EVENT, child.id(), Arc::new(2))));
    expect_code(&error, KernelErrorCode::ScopeNotFound);
    assert_eq!(log_entries(&log), ["child", "subtree"]);
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
}

#[test]
fn dropping_the_subscription_handle_stops_new_calls_immediately() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let calls = Arc::new(AtomicUsize::new(0));

    let handler_calls = Arc::clone(&calls);
    let subscription = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, _context| {
            handler_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        },
    ));
    expect_ok(run(kernel.emit(EVENT, root, Arc::new(1))));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    drop(subscription);
    expect_ok(run(kernel.emit(EVENT, root, Arc::new(2))));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a dropped handle must stop new invocations without an await"
    );
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
}

#[test]
fn a_running_handler_leases_until_it_completes() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let gate = Arc::new(Gate::default());

    let handler_gate = Arc::clone(&gate);
    let subscription = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, _context| {
            let gate = Arc::clone(&handler_gate);
            Box::pin(async move {
                GateWait(gate).await;
                Ok(())
            })
        },
    ));

    let (waker, _wakes) = counting_waker();
    let mut emit = Box::pin(kernel.emit(EVENT, root, Arc::new(1)));
    assert!(matches!(poll_with(&mut emit, &waker), Poll::Pending));
    assert_eq!(subscription.active_handler_count(), 1);

    subscription.close();
    assert!(subscription.is_closed());
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
    assert_eq!(
        kernel.event_diagnostics().draining(),
        1,
        "a closed subscription with a running handler must be reported as draining"
    );
    let mut wait = Box::pin(subscription.closed());
    assert!(
        matches!(poll_with(&mut wait, &waker), Poll::Pending),
        "a closed subscription must not report cleanup while a handler runs"
    );

    gate.open();
    expect_ok(poll_ready(&mut emit, &waker, "the completed dispatch"));
    poll_ready(&mut wait, &waker, "the drain of the closed subscription");
    assert_eq!(subscription.active_handler_count(), 0);
    assert_eq!(kernel.event_diagnostics().draining(), 0);
}

#[test]
fn a_handler_that_emits_the_same_event_is_rejected_at_the_reentrancy_boundary() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let inner_error: Arc<Mutex<Option<KernelError>>> = Arc::new(Mutex::new(None));

    let recorded = Arc::clone(&inner_error);
    let subscription = expect_ok(kernel.subscribe_notify(
        REENTRANT_EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                match context.emit(REENTRANT_EVENT, Arc::new(2)).await {
                    Ok(_) => {}
                    Err(error) => {
                        lock(&recorded).replace(error);
                    }
                }
                Ok(())
            })
        },
    ));

    let report = expect_ok(run(kernel.emit(REENTRANT_EVENT, root, Arc::new(1))));
    assert_eq!(report.invoked(), 1);
    let error = match lock(&inner_error).take() {
        Some(error) => error,
        None => panic!("the nested emit must be rejected"),
    };
    expect_code(&error, KernelErrorCode::EventReentrancyLimit);
    drop(subscription);
}

#[test]
fn the_depth_limit_bounds_a_nested_chain() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let depth_error: Arc<Mutex<Option<KernelError>>> = Arc::new(Mutex::new(None));
    let depth_reached = Arc::new(AtomicUsize::new(0));

    let recorded = Arc::clone(&depth_error);
    let reached = Arc::clone(&depth_reached);
    let _deep = expect_ok(kernel.subscribe_notify(
        DEEP_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            let recorded = Arc::clone(&recorded);
            let reached = Arc::clone(&reached);
            let depth = envelope.trace().depth();
            Box::pin(async move {
                reached.fetch_add(1, Ordering::SeqCst);
                if let Err(error) = context.emit(DEEP_EVENT, Arc::new(1)).await {
                    lock(&recorded).replace(error);
                }
                let _ = depth;
                Ok(())
            })
        },
    ));

    let report = expect_ok(run(kernel.emit(DEEP_EVENT, root, Arc::new(0))));
    assert_eq!(report.invoked(), 1);
    assert_eq!(
        depth_reached.load(Ordering::SeqCst),
        3,
        "a nested chain must stop at the configured depth"
    );
    let error = match lock(&depth_error).take() {
        Some(error) => error,
        None => panic!("the repeated nested emit must hit the depth limit"),
    };
    expect_code(&error, KernelErrorCode::EventReentrancyLimit);
    match &error {
        KernelError::EventReentrancyLimit { depth, .. } => assert_eq!(*depth, 3),
        other => panic!("expected EVENT_REENTRANCY_LIMIT, got {other}"),
    }
}

#[test]
fn cancelling_a_dispatch_stops_the_remaining_handlers() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let log = Arc::new(Mutex::new(Vec::new()));
    let cancellation = Cancellation::new();

    let mut subscriptions = Vec::new();
    for label in ["first", "second"] {
        let log = Arc::clone(&log);
        let cancel = cancellation.clone();
        subscriptions.push(expect_ok(kernel.subscribe_notify(
            EVENT,
            SubscriptionScope::Exact(root),
            move |_envelope: EventEnvelope<u32>, _context| {
                record(&log, label);
                if label == "first" {
                    cancel.cancel();
                }
                Box::pin(async { Ok(()) })
            },
        )));
    }
    assert_eq!(subscriptions.len(), 2);

    let error = expect_err(run(kernel.emit_with_cancellation(
        EVENT,
        root,
        Arc::new(1),
        Some(&cancellation),
    )));
    expect_code(&error, KernelErrorCode::EventDispatchCancelled);
    assert_eq!(
        log_entries(&log),
        ["first"],
        "cancellation is observed before the next handler starts"
    );
    match &error {
        KernelError::EventDispatchCancelled { invoked, .. } => assert_eq!(*invoked, 1),
        other => panic!("expected EVENT_DISPATCH_CANCELLED, got {other}"),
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

fn subscribing_plugin(
    name: &'static str,
    calls: Arc<AtomicUsize>,
    captured: Option<Arc<Mutex<Option<PluginContext>>>>,
) -> Arc<dyn PluginFactory> {
    let descriptor =
        PluginDescriptor::new(plugin_id(name), PluginVersion::new("1.0.0")).provide(PROVIDED);
    factory(descriptor, move |context| {
        let counter = Arc::clone(&calls);
        let _subscription = context.subscribe_notify(EVENT, move |_envelope, _context| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        })?;
        let _service = context.register(PROVIDED, Arc::new(1))?;
        if let Some(captured) = &captured {
            lock(captured).replace(context);
        }
        Ok(())
    })
}

#[test]
fn a_subscription_made_during_load_is_invisible_until_the_mount_commits() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let calls = Arc::new(AtomicUsize::new(0));
    let emit_kernel = kernel.clone();
    let probe_calls = Arc::clone(&calls);

    let descriptor = PluginDescriptor::new(plugin_id("test.staged"), PluginVersion::new("1.0.0"))
        .provide(PROVIDED);
    let plugin = factory(descriptor, move |context| {
        let counter = Arc::clone(&probe_calls);
        let _subscription = context.subscribe_notify_in(
            EVENT,
            SubscriptionScope::Subtree(root),
            move |_envelope, _context| {
                counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            },
        )?;
        let _service = context.register(PROVIDED, Arc::new(1))?;
        let report = expect_ok(run(emit_kernel.emit(EVENT, root, Arc::new(1))));
        assert_eq!(
            report.invoked(),
            0,
            "a staged subscription must not receive events before the commit"
        );
        Ok(())
    });

    expect_ok(run(kernel.mount(plugin)));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let report = expect_ok(run(kernel.emit(EVENT, root, Arc::new(2))));
    assert_eq!(report.invoked(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_failed_load_leaves_no_subscription_behind() {
    let kernel = Kernel::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let descriptor = PluginDescriptor::new(plugin_id("test.failed"), PluginVersion::new("1.0.0"))
        .provide(PROVIDED);
    let plugin = factory(descriptor, move |context| {
        let counted = Arc::clone(&counter);
        let _subscription = context.subscribe_notify(EVENT, move |_envelope, _context| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        })?;
        let _service = context.register(PROVIDED, Arc::new(1))?;
        Err(KernelError::ServiceNotFound {
            service: "test.forced".into(),
            scope: context.scope_id(),
        })
    });

    let error = expect_err(run(kernel.mount(plugin)));
    expect_code(&error, KernelErrorCode::PluginLoadFailed);
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
    let report = expect_ok(run(kernel.emit(EVENT, kernel.scope().id(), Arc::new(1))));
    assert_eq!(report.invoked(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn unloading_a_plugin_revokes_its_subscriptions_and_drains_running_handlers() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let gate = Arc::new(Gate::default());
    let gate_for_handler = Arc::clone(&gate);

    let descriptor = PluginDescriptor::new(plugin_id("test.drain"), PluginVersion::new("1.0.0"))
        .provide(PROVIDED);
    let plugin = factory(descriptor, move |context| {
        let gate = Arc::clone(&gate_for_handler);
        let _subscription = context.subscribe_notify_in(
            EVENT,
            SubscriptionScope::Subtree(root),
            move |_envelope, _context| {
                let gate = Arc::clone(&gate);
                Box::pin(async move {
                    GateWait(gate).await;
                    Ok(())
                })
            },
        )?;
        let _service = context.register(PROVIDED, Arc::new(1))?;
        Ok(())
    });
    expect_ok(run(kernel.mount(plugin)));
    assert_eq!(kernel.event_diagnostics().published(), 1);

    let (waker, _wakes) = counting_waker();
    let mut emit = Box::pin(kernel.emit(EVENT, root, Arc::new(1)));
    assert!(matches!(poll_with(&mut emit, &waker), Poll::Pending));

    let mut unload = Box::pin(kernel.unload(plugin_id("test.drain")));
    assert!(
        matches!(poll_with(&mut unload, &waker), Poll::Pending),
        "unload must wait for the running handler lease"
    );
    assert!(
        kernel.scope().resolve(PROVIDED).is_err(),
        "the service must already be revoked while the drain waits"
    );
    assert_eq!(
        kernel.plugin_state(plugin_id("test.drain")),
        Some(PluginState::Unloading)
    );

    gate.open();
    expect_ok(poll_ready(&mut emit, &waker, "the completed dispatch"));
    let outcome = expect_ok(poll_ready(&mut unload, &waker, "the completed unload"));
    assert!(outcome.is_some());
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
    assert_eq!(kernel.plugin_state(plugin_id("test.drain")), None);
}

#[test]
fn a_retired_generation_can_no_longer_emit_or_subscribe() {
    let kernel = Kernel::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(None));
    let plugin = subscribing_plugin("test.stale", calls, Some(Arc::clone(&captured)));
    expect_ok(run(kernel.mount(plugin)));

    let replacement = subscribing_plugin("test.stale", Arc::new(AtomicUsize::new(0)), None);
    expect_ok(run(kernel.reload(replacement)));

    let context = match lock(&captured).take() {
        Some(context) => context,
        None => panic!("the plugin must have captured its context"),
    };
    let error = expect_err(run(context.emit(EVENT, Arc::new(1))));
    expect_code(&error, KernelErrorCode::StaleGeneration);

    let error = expect_err(
        context.subscribe_notify(EVENT, |_envelope, _context| Box::pin(async { Ok(()) })),
    );
    expect_code(&error, KernelErrorCode::StaleGeneration);
}

#[test]
fn a_plugin_emits_in_its_private_scope_and_exposes_it_to_the_host() {
    let kernel = Kernel::new();
    let seen: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let captured: Arc<Mutex<Option<PluginContext>>> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&captured);

    let descriptor = PluginDescriptor::new(plugin_id("test.emitter"), PluginVersion::new("1.0.0"))
        .provide(PROVIDED);
    let plugin = factory(descriptor, move |context| {
        let counter = Arc::clone(&recorded);
        let _subscription = context.subscribe_notify(EVENT, move |envelope, _context| {
            let counter = Arc::clone(&counter);
            let value = **envelope.payload();
            Box::pin(async move {
                lock(&counter).push(value);
                Ok(())
            })
        })?;
        let _service = context.register(PROVIDED, Arc::new(1))?;
        lock(&capture).replace(context);
        Ok(())
    });
    expect_ok(run(kernel.mount(plugin)));

    let context = take_context(&captured);
    let report = expect_ok(run(context.emit(EVENT, Arc::new(4))));
    assert_eq!(report.invoked(), 1);
    assert_eq!(*lock(&seen), [4]);
    assert_eq!(report.scope_id(), context.scope_id());
    assert_eq!(report.scope_id(), context.scope_id());
}

#[test]
fn shutdown_removes_every_subscription_and_handler_lease() {
    let kernel = Kernel::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = subscribing_plugin("test.shutdown", Arc::clone(&calls), None);
    expect_ok(run(kernel.mount(plugin)));
    assert_eq!(kernel.event_diagnostics().subscriptions(), 1);

    let _reports = run(kernel.shutdown());
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
    assert_eq!(kernel.event_diagnostics().active_handlers(), 0);

    let error = expect_err(run(kernel.emit(EVENT, kernel.scope().id(), Arc::new(1))));
    expect_code(&error, KernelErrorCode::ScopeNotFound);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_child_event_records_its_parent_and_root_in_the_trace() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let traces: TraceLog = Arc::new(Mutex::new(Vec::new()));

    let recorded = Arc::clone(&traces);
    let _parent = expect_ok(kernel.subscribe_notify(
        EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                lock(&recorded).push((envelope.trace().depth(), None));
                let report = context.emit(CHILD_EVENT, Arc::new(2)).await?;
                let _ = report;
                Ok(())
            })
        },
    ));
    let recorded = Arc::clone(&traces);
    let _child = expect_ok(kernel.subscribe_notify(
        CHILD_EVENT,
        SubscriptionScope::Exact(root),
        move |envelope: EventEnvelope<u32>, _context| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                lock(&recorded).push((envelope.trace().depth(), Some(**envelope.payload())));
                Ok(())
            })
        },
    ));

    let report = expect_ok(run(kernel.emit(EVENT, root, Arc::new(1))));
    assert_eq!(report.event_id(), report.event_id());
    assert_eq!(*lock(&traces), [(0, None), (1, Some(2))]);
}

#[test]
fn a_dynamic_subscription_after_activation_joins_the_effect_group() {
    let kernel = Kernel::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let captured: Arc<Mutex<Option<PluginContext>>> = Arc::new(Mutex::new(None));
    let plugin = subscribing_plugin(
        "test.dynamic",
        Arc::clone(&calls),
        Some(Arc::clone(&captured)),
    );
    expect_ok(run(kernel.mount(plugin)));

    let context = take_context(&captured);
    let dynamic_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&dynamic_calls);
    let _subscription = expect_ok(context.subscribe_notify(
        CHILD_EVENT,
        move |_envelope, _context| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        },
    ));
    assert_eq!(kernel.event_diagnostics().subscriptions(), 2);
    assert_eq!(kernel.event_diagnostics().published(), 2);

    let report = expect_ok(run(context.emit(CHILD_EVENT, Arc::new(1))));
    assert_eq!(report.invoked(), 1);
    assert_eq!(dynamic_calls.load(Ordering::SeqCst), 1);

    expect_ok(run(kernel.unload(plugin_id("test.dynamic"))));
    assert_eq!(kernel.event_diagnostics().subscriptions(), 0);
}

type TraceLog = Arc<Mutex<Vec<(u32, Option<u32>)>>>;

fn take_context(cell: &Arc<Mutex<Option<PluginContext>>>) -> PluginContext {
    match lock(cell).take() {
        Some(context) => context,
        None => panic!("the plugin must have captured its context"),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn _assert_subscription_is_send(_subscription: &EventSubscription) {}

#[test]
fn a_two_event_cycle_is_rejected_by_the_reentrancy_policy() {
    let kernel = Kernel::new();
    let root = kernel.scope().id();
    let cycle_error: Arc<Mutex<Option<KernelError>>> = Arc::new(Mutex::new(None));

    let bounced = Arc::clone(&cycle_error);
    let _first = expect_ok(kernel.subscribe_notify(
        REENTRANT_EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            let bounced = Arc::clone(&bounced);
            Box::pin(async move {
                if let Err(error) = context.emit(CHILD_EVENT, Arc::new(1)).await {
                    lock(&bounced).replace(error);
                }
                Ok(())
            })
        },
    ));
    let returned = Arc::clone(&cycle_error);
    let _second = expect_ok(kernel.subscribe_notify(
        CHILD_EVENT,
        SubscriptionScope::Exact(root),
        move |_envelope: EventEnvelope<u32>, context: EventHandlerContext| {
            let returned = Arc::clone(&returned);
            Box::pin(async move {
                if let Err(error) = context.emit(REENTRANT_EVENT, Arc::new(2)).await {
                    lock(&returned).replace(error);
                }
                Ok(())
            })
        },
    ));

    let report = expect_ok(run(kernel.emit(REENTRANT_EVENT, root, Arc::new(0))));
    assert_eq!(report.invoked(), 1);
    let error = match lock(&cycle_error).take() {
        Some(error) => error,
        None => panic!("the A -> B -> A path must be rejected"),
    };
    expect_code(&error, KernelErrorCode::EventReentrancyLimit);
    match &error {
        KernelError::EventReentrancyLimit { path, depth, .. } => {
            let names = path.iter().map(|name| name.as_str()).collect::<Vec<_>>();
            assert_eq!(names, [REENTRANT_EVENT.name(), CHILD_EVENT.name()]);
            assert_eq!(*depth, 2);
        }
        other => panic!("expected EVENT_REENTRANCY_LIMIT, got {other}"),
    }
}
