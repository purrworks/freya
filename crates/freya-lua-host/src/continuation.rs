//! The host asynchronous continuation seam.
//!
//! A Lua task suspends on host work and yields to the realm owner thread. The
//! host receives a [`HostContinuation`] for that wait and settles it exactly
//! once with a value, a structured failure or cancellation. Settling wakes the
//! realm by publishing one completion event; the owner thread resumes the
//! matching coroutine with the recorded outcome. Later calls after the first
//! settlement, or after the realm closed, are rejected and never wake or touch
//! the Lua state again.
//!
//! The seam is pure signalling: the Lua host owns no timer, executor or
//! runtime. A host dispatcher decides where the timer or future runs and when
//! it settles the continuation.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::value::HostValue;

/// What the realm owner must deliver when it resumes one waiting task.
#[derive(Clone, Debug)]
pub(crate) enum ContinuationOutcome {
    /// The host operation succeeded with a bounded value.
    Value(HostValue),
    /// The host operation failed or was cancelled.
    Error(LuaHostError),
}

/// The realm-side hook a continuation uses to wake the owner thread.
///
/// The realm implementation checks `is_owner_thread` so a continuation that
/// settles synchronously inside a Lua call does not enqueue work behind the
/// active invocation; the owner thread drains its local wake list at the next
/// safe point. A cross-thread settlement enqueues one wake command on the
/// bounded realm queue.
pub(crate) trait AsyncWakeSignal: Send + Sync {
    /// Returns whether the current thread is the realm owner thread.
    fn is_owner_thread(&self) -> bool;

    /// Returns whether the realm has closed or already terminated.
    fn is_closed(&self) -> bool;

    /// Wakes the owner loop after a continuation settled on another thread.
    fn notify(&self);
}

/// The shared completion queue between host threads and one realm owner.
pub(crate) struct AsyncWake {
    signal: Arc<dyn AsyncWakeSignal>,
    events: Mutex<VecDeque<(u64, u64)>>,
}

impl AsyncWake {
    /// Creates a wake queue bound to one realm signal.
    pub(crate) fn new(signal: Arc<dyn AsyncWakeSignal>) -> Self {
        Self {
            signal,
            events: Mutex::new(VecDeque::new()),
        }
    }

    /// Returns whether the owning realm is closed or terminated.
    pub(crate) fn is_closed(&self) -> bool {
        self.signal.is_closed()
    }

    /// Publishes one completion event for a task wait.
    fn publish(&self, task_id: u64, wait_id: u64) {
        if self.signal.is_closed() {
            return;
        }
        lock(&self.events).push_back((task_id, wait_id));
        if !self.signal.is_owner_thread() {
            self.signal.notify();
        }
    }

    /// Removes every completion event published since the last drain.
    pub(crate) fn take_events(&self) -> Vec<(u64, u64)> {
        let mut events = lock(&self.events);
        events.drain(..).collect()
    }

    /// Discards completion events during realm teardown.
    pub(crate) fn clear(&self) {
        lock(&self.events).clear();
    }
}

/// The host-visible handle for one pending Lua await.
///
/// A continuation may be cloned and moved to another thread. Exactly one of
/// [`HostContinuation::complete`], [`HostContinuation::fail`] or
/// [`HostContinuation::cancel`] settles it; the first accepted call wakes the
/// realm once and every later call returns `false`. Settling after the realm
/// closed or failed also returns `false` and never touches disposed Lua state.
/// When the waiting task is cancelled or the realm closes, the realm settles
/// the continuation itself so a late host completion is ignored.
#[derive(Clone)]
pub struct HostContinuation {
    inner: Arc<HostContinuationInner>,
}

struct HostContinuationInner {
    task_id: u64,
    wait_id: u64,
    wake: Arc<AsyncWake>,
    outcome: Mutex<Option<ContinuationOutcome>>,
}

impl HostContinuation {
    /// Creates a continuation for one task wait inside the realm.
    pub(crate) fn new(task_id: u64, wait_id: u64, wake: Arc<AsyncWake>) -> Self {
        Self {
            inner: Arc::new(HostContinuationInner {
                task_id,
                wait_id,
                wake,
                outcome: Mutex::new(None),
            }),
        }
    }

    /// Resumes the waiting Lua task with a bounded host value.
    ///
    /// Returns `true` when this call settled the continuation and `false` when
    /// it was already settled or the realm is closed.
    pub fn complete(&self, value: HostValue) -> bool {
        self.settle(ContinuationOutcome::Value(value))
    }

    /// Resumes the waiting Lua task with a structured host failure.
    ///
    /// Returns `true` when this call settled the continuation and `false` when
    /// it was already settled or the realm is closed.
    pub fn fail(&self, error: LuaHostError) -> bool {
        self.settle(ContinuationOutcome::Error(error))
    }

    /// Resumes the waiting Lua task with `CANCELLED`.
    ///
    /// Returns `true` when this call settled the continuation and `false` when
    /// it was already settled or the realm is closed.
    pub fn cancel(&self) -> bool {
        self.settle(ContinuationOutcome::Error(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the host async operation was cancelled",
        )))
    }

    /// Returns whether the continuation has been settled.
    ///
    /// The realm also settles a pending continuation when the waiting task is
    /// cancelled or the realm closes, so a host that observes `true` must not
    /// expect a later completion to resume any Lua code.
    pub fn is_settled(&self) -> bool {
        lock(&self.inner.outcome).is_some()
    }

    fn settle(&self, outcome: ContinuationOutcome) -> bool {
        if self.inner.wake.is_closed() {
            return false;
        }
        self.settle_inner(outcome, true)
    }

    fn settle_inner(&self, outcome: ContinuationOutcome, publish: bool) -> bool {
        let mut slot = lock(&self.inner.outcome);
        if slot.is_some() {
            return false;
        }
        *slot = Some(outcome);
        drop(slot);
        if publish {
            self.inner
                .wake
                .publish(self.inner.task_id, self.inner.wait_id);
        }
        true
    }

    /// Reads the recorded outcome without consuming settlement state.
    pub(crate) fn outcome(&self) -> Option<ContinuationOutcome> {
        lock(&self.inner.outcome).clone()
    }

    /// Settles a pending continuation during realm teardown without waking.
    pub(crate) fn close_for_shutdown(&self) {
        let _settled = self.settle_inner(
            ContinuationOutcome::Error(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm closed while the host operation was pending",
            )),
            false,
        );
    }
}

impl fmt::Debug for HostContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostContinuation")
            .field("task_id", &self.inner.task_id)
            .field("wait_id", &self.inner.wait_id)
            .field("settled", &self.is_settled())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RecordingSignal {
        closed: AtomicBool,
        owner: bool,
        notified: AtomicUsize,
    }

    impl AsyncWakeSignal for RecordingSignal {
        fn is_owner_thread(&self) -> bool {
            self.owner
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Acquire)
        }

        fn notify(&self) {
            let _previous = self.notified.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn wake(owner: bool) -> (Arc<RecordingSignal>, Arc<AsyncWake>) {
        let signal = Arc::new(RecordingSignal {
            closed: AtomicBool::new(false),
            owner,
            notified: AtomicUsize::new(0),
        });
        let wake = Arc::new(AsyncWake::new(
            Arc::clone(&signal) as Arc<dyn AsyncWakeSignal>
        ));
        (signal, wake)
    }

    #[test]
    fn a_continuation_settles_at_most_once_and_wakes_once() {
        let (signal, wake) = wake(false);
        let continuation = HostContinuation::new(7, 9, Arc::clone(&wake));
        assert!(!continuation.is_settled());
        assert!(continuation.complete(HostValue::Integer(1)));
        assert!(continuation.is_settled());
        assert!(!continuation.complete(HostValue::Integer(2)));
        assert!(!continuation.fail(LuaHostError::new(LuaHostErrorCode::HostFailed, "late")));
        assert!(!continuation.cancel());
        assert_eq!(signal.notified.load(Ordering::Acquire), 1);
        assert_eq!(wake.take_events(), vec![(7, 9)]);
        assert!(wake.take_events().is_empty());
        assert!(matches!(
            continuation.outcome(),
            Some(ContinuationOutcome::Value(HostValue::Integer(1)))
        ));
    }

    #[test]
    fn an_owner_thread_completion_records_a_wake_without_notifying() {
        let (signal, wake) = wake(true);
        let continuation = HostContinuation::new(1, 2, Arc::clone(&wake));
        assert!(continuation.fail(LuaHostError::new(LuaHostErrorCode::HostFailed, "boom")));
        assert_eq!(signal.notified.load(Ordering::Acquire), 0);
        assert_eq!(wake.take_events(), vec![(1, 2)]);
    }

    #[test]
    fn completion_after_close_is_rejected() {
        let (signal, wake) = wake(false);
        let continuation = HostContinuation::new(1, 2, Arc::clone(&wake));
        signal.closed.store(true, Ordering::Release);
        assert!(!continuation.complete(HostValue::Null));
        assert!(!continuation.is_settled());
    }

    #[test]
    fn shutdown_settlement_rejects_late_completion_without_waking() {
        let (signal, wake) = wake(false);
        let continuation = HostContinuation::new(1, 2, Arc::clone(&wake));
        continuation.close_for_shutdown();
        assert!(continuation.is_settled());
        assert!(!continuation.complete(HostValue::Null));
        assert_eq!(signal.notified.load(Ordering::Acquire), 0);
        assert!(wake.take_events().is_empty());
        assert!(matches!(
            continuation.outcome(),
            Some(ContinuationOutcome::Error(error))
                if error.code() == LuaHostErrorCode::RealmClosed
        ));
    }

    #[test]
    fn concurrent_settlement_accepts_exactly_one_winner() {
        let (signal, wake) = wake(false);
        let continuation = HostContinuation::new(3, 4, Arc::clone(&wake));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let first = {
            let continuation = continuation.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                continuation.complete(HostValue::Integer(1))
            })
        };
        let second = {
            let continuation = continuation.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                continuation.fail(LuaHostError::new(LuaHostErrorCode::HostFailed, "race"))
            })
        };
        let first = match first.join() {
            Ok(won) => won,
            Err(_) => panic!("the first settlement thread panicked"),
        };
        let second = match second.join() {
            Ok(won) => won,
            Err(_) => panic!("the second settlement thread panicked"),
        };
        assert_ne!(first, second, "exactly one settlement must win");
        assert_eq!(signal.notified.load(Ordering::Acquire), 1);
        assert_eq!(wake.take_events(), vec![(3, 4)]);
    }
}
