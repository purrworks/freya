//! Concurrent drain behaviour: one cleanup execution, shared completion and
//! resumable cancellation.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::{
    Cancellation, DrainOutcome, DrainReport, Effect, EffectGroup, EffectGroupState, Generation,
    KernelError, KernelErrorCode, OwnerId, PanicStage, PluginId,
};

fn plugin_id(name: &'static str) -> PluginId {
    PluginId::new(name)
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

/// A one-shot gate whose wait future is woken by `open`.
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

fn group(name: &'static str) -> EffectGroup {
    EffectGroup::new(plugin_id(name), OwnerId::allocate(), Generation::allocate())
}

fn log_effect(log: &Arc<Mutex<Vec<&'static str>>>, entry: &'static str) -> Effect {
    let log = Arc::clone(log);
    Effect::new(
        entry,
        || {},
        move || {
            let log = Arc::clone(&log);
            Box::pin(async move {
                lock(&log).push(entry);
                Ok(())
            })
        },
    )
}

#[test]
fn a_second_concurrent_drain_waits_for_the_first_and_shares_the_final_report() {
    let group = group("test.concurrent-drain");
    let gate = Gate::new();
    let log = Arc::new(Mutex::new(Vec::new()));

    expect_ok(group.add(log_effect(&log, "first")));
    let second_gate = Arc::clone(&gate);
    let second_log = Arc::clone(&log);
    expect_ok(group.add(Effect::new(
        "second",
        || {},
        move || {
            let gate = Arc::clone(&second_gate);
            let log = Arc::clone(&second_log);
            Box::pin(async move {
                gate.wait().await;
                lock(&log).push("second");
                Ok(())
            })
        },
    )));

    let cancellation = Cancellation::new();
    let mut first = Box::pin(group.drain_with_cancellation(&cancellation));
    let mut second = Box::pin(group.drain());
    let (waker, _wakes) = counting_waker();

    poll_pending(&mut first, &waker, "the first drain");
    poll_pending(&mut second, &waker, "the second drain");
    assert_eq!(group.state(), EffectGroupState::Draining);

    gate.open();

    let first_report = match poll_ready(&mut first, &waker, "the first drain") {
        DrainOutcome::Completed(report) => report,
        DrainOutcome::Cancelled { active_leases } => {
            panic!("the first drain was cancelled with {active_leases} lease(s)")
        }
    };
    let second_report = poll_ready(&mut second, &waker, "the second drain");

    assert!(first_report.is_clean(), "{first_report:?}");
    assert_eq!(first_report.generation(), second_report.generation());
    assert_eq!(
        first_report.failures().len(),
        second_report.failures().len()
    );
    assert_eq!(lock(&log).as_slice(), ["second", "first"]);
    assert_eq!(group.state(), EffectGroupState::Disposed);
}

#[test]
fn the_second_drain_takes_over_when_the_first_driver_is_cancelled() {
    let group = group("test.drain-handover");
    let gate = Gate::new();
    let log = Arc::new(Mutex::new(Vec::new()));

    let cleanup_gate = Arc::clone(&gate);
    let cleanup_log = Arc::clone(&log);
    expect_ok(group.add(Effect::new(
        "gated",
        || {},
        move || {
            let gate = Arc::clone(&cleanup_gate);
            let log = Arc::clone(&cleanup_log);
            Box::pin(async move {
                gate.wait().await;
                lock(&log).push("gated");
                Ok(())
            })
        },
    )));

    let cancellation = Cancellation::new();
    let mut first = Box::pin(group.drain_with_cancellation(&cancellation));
    let mut second = Box::pin(group.drain());
    let (waker, _wakes) = counting_waker();

    poll_pending(&mut first, &waker, "the first drain");
    poll_pending(&mut second, &waker, "the second drain");

    cancellation.cancel();
    let outcome = poll_ready(&mut first, &waker, "the cancelled first drain");
    match outcome {
        DrainOutcome::Cancelled { active_leases } => assert_eq!(active_leases, 0),
        DrainOutcome::Completed(report) => panic!("the cancelled drain completed: {report:?}"),
    }
    assert_eq!(group.state(), EffectGroupState::Draining);

    gate.open();
    let report = poll_ready(&mut second, &waker, "the taking-over drain");
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(lock(&log).as_slice(), ["gated"]);
    assert_eq!(group.state(), EffectGroupState::Disposed);
}

#[test]
fn a_cancelled_drain_resumes_and_still_aggregates_every_failure() {
    let group = group("test.drain-failure-resume");
    let gate = Gate::new();
    let failure_scope = freya_kernel::Scope::new_root().id();

    expect_ok(group.add(Effect::new(
        "failing",
        || {},
        move || {
            Box::pin(async move {
                Err(KernelError::ServiceNotFound {
                    service: "test.drain-failure-resume".into(),
                    scope: failure_scope,
                })
            })
        },
    )));

    let cleanup_gate = Arc::clone(&gate);
    expect_ok(group.add(Effect::new(
        "gated",
        || {},
        move || {
            let gate = Arc::clone(&cleanup_gate);
            Box::pin(async move {
                gate.wait().await;
                Ok(())
            })
        },
    )));

    let cancellation = Cancellation::new();
    let mut cancelled = Box::pin(group.drain_with_cancellation(&cancellation));
    let (waker, _wakes) = counting_waker();
    poll_pending(&mut cancelled, &waker, "the gated drain");
    cancellation.cancel();
    let outcome = poll_ready(&mut cancelled, &waker, "the cancelled drain");
    match outcome {
        DrainOutcome::Cancelled { active_leases } => assert_eq!(active_leases, 0),
        DrainOutcome::Completed(report) => panic!("the cancelled drain completed: {report:?}"),
    }

    gate.open();
    let report: DrainReport = ready(group.drain());
    assert_eq!(report.failures().len(), 1);
    expect_code(&report.failures()[0], KernelErrorCode::ServiceNotFound);
    assert_eq!(group.state(), EffectGroupState::Disposed);
}

#[test]
fn a_panicking_revoke_still_runs_the_remaining_revocations_without_leaking_its_payload() {
    let group = EffectGroup::new(
        plugin_id("test.revoke-panic"),
        OwnerId::allocate(),
        Generation::allocate(),
    );
    let revoked = Arc::new(AtomicUsize::new(0));
    expect_ok(group.add(Effect::new(
        "panicking",
        || panic!("revoke-secret-payload"),
        || Box::pin(async { Ok::<(), KernelError>(()) }),
    )));
    let remaining = Arc::clone(&revoked);
    expect_ok(group.add(Effect::new(
        "remaining",
        move || {
            remaining.fetch_add(1, Ordering::SeqCst);
        },
        || Box::pin(async { Ok::<(), KernelError>(()) }),
    )));

    group.revoke();
    assert_eq!(
        revoked.load(Ordering::SeqCst),
        1,
        "a panicking revoke must not skip the remaining revoke callbacks"
    );

    let report = ready(group.drain());
    assert_eq!(report.failures().len(), 1, "{report:?}");
    expect_code(&report.failures()[0], KernelErrorCode::PluginPanicked);
    match &report.failures()[0] {
        KernelError::PluginPanicked { stage, .. } => assert_eq!(*stage, PanicStage::Revoke),
        other => panic!("expected PLUGIN_PANICKED, got {other}"),
    }
    let rendered = format!("{report:?}");
    assert!(
        !rendered.contains("revoke-secret-payload"),
        "the panic payload leaked into the drain report: {rendered}"
    );
    assert_eq!(group.state(), EffectGroupState::Disposed);
}
