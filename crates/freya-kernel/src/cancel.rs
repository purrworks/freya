//! Cooperative cancellation for kernel drains.
//!
//! A [`Cancellation`] is a shared token rather than a timer. The kernel does
//! not own an executor or a clock, so a supervisor that has its own deadline
//! cancels this token when that deadline expires. Waiting code registers a
//! [`Waker`] and is woken exactly once on cancellation; nothing polls a flag
//! in a loop.
//!
//! A token may be shared by several concurrent operations. Every waiter
//! registers under its own identity, so one cancellation wakes all of them and
//! a waiter that stops waiting removes only its own registration. The registry
//! is cleaned on cancellation and when a waiter is dropped; it cannot retain
//! an unbounded history of dead wakers.
//!
//! Cancellation is cooperative and observable only at the wait points the
//! kernel documents. It never interrupts a running cleanup callback.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

/// A cloneable cancellation signal shared by a supervisor and one or more
/// kernel operations.
///
/// Every clone observes the same state. Calling [`Cancellation::cancel`] is
/// idempotent and wakes every registered waiter, so a caller that has already
/// registered interest does not need to poll [`Cancellation::is_cancelled`].
/// Concurrent waits are supported: each wait owns a distinct registration and
/// cancellation wakes all of them.
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    state: Arc<CancellationState>,
}

impl Cancellation {
    /// Creates an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the token cancelled and wakes every current waiter.
    ///
    /// A later registration observes the cancelled state immediately; the
    /// wake is not lost when cancellation and registration race.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        let wakers = {
            let mut waiters = lock(&self.state.waiters);
            std::mem::take(&mut *waiters)
                .into_values()
                .collect::<Vec<Waker>>()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Returns whether this token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// Returns a future that completes when the token is cancelled.
    ///
    /// The future is cancellation safe: dropping it before completion removes
    /// only its own registration, and a later wait still observes a cancelled
    /// token.
    pub fn cancelled(&self) -> CancellationWait {
        CancellationWait {
            state: Arc::clone(&self.state),
            id: self.state.next_waiter.fetch_add(1, Ordering::Relaxed),
            registered: false,
        }
    }

    /// Allocates an identity for a waiter that manages its registration
    /// directly.
    pub(crate) fn waiter_id(&self) -> u64 {
        self.state.next_waiter.fetch_add(1, Ordering::Relaxed)
    }

    /// Registers or replaces the waker stored under `id`.
    pub(crate) fn register_waker(&self, id: u64, waker: &Waker) {
        lock(&self.state.waiters).insert(id, waker.clone());
    }

    /// Removes the registration stored under `id`, if it still exists.
    pub(crate) fn remove_waker(&self, id: u64) {
        let _removed = lock(&self.state.waiters).remove(&id);
    }
}

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    next_waiter: AtomicU64,
    waiters: Mutex<BTreeMap<u64, Waker>>,
}

/// The future returned by [`Cancellation::cancelled`].
pub struct CancellationWait {
    state: Arc<CancellationState>,
    id: u64,
    registered: bool,
}

impl CancellationWait {
    fn clear(&mut self) {
        if self.registered {
            self.registered = false;
            let _removed = lock(&self.state.waiters).remove(&self.id);
        }
    }
}

impl Future for CancellationWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.state.cancelled.load(Ordering::Acquire) {
            this.clear();
            return Poll::Ready(());
        }

        {
            let mut waiters = lock(&this.state.waiters);
            waiters.insert(this.id, context.waker().clone());
        }
        this.registered = true;

        if this.state.cancelled.load(Ordering::Acquire) {
            this.clear();
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for CancellationWait {
    fn drop(&mut self) {
        self.clear();
    }
}

impl std::fmt::Debug for CancellationWait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CancellationWait")
            .field("cancelled", &self.state.cancelled.load(Ordering::Acquire))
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
    use std::task::{Context, Poll, Waker};

    #[test]
    fn cancellation_is_level_triggered_and_wakes_registered_waiters() {
        let cancellation = Cancellation::new();
        let mut wait = Box::pin(cancellation.cancelled());
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);

        assert!(matches!(wait.as_mut().poll(&mut context), Poll::Pending));

        cancellation.cancel();
        assert!(cancellation.is_cancelled());
        assert!(matches!(wait.as_mut().poll(&mut context), Poll::Ready(())));

        let mut late = Box::pin(cancellation.cancelled());
        assert!(matches!(late.as_mut().poll(&mut context), Poll::Ready(())));
    }

    #[test]
    fn one_token_wakes_every_concurrent_waiter() {
        let cancellation = Cancellation::new();
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut waits = (0..3)
            .map(|_| Box::pin(cancellation.cancelled()))
            .collect::<Vec<_>>();

        for wait in &mut waits {
            assert!(matches!(wait.as_mut().poll(&mut context), Poll::Pending));
        }
        assert_eq!(lock(&cancellation.state.waiters).len(), 3);

        cancellation.cancel();

        for wait in &mut waits {
            assert!(matches!(wait.as_mut().poll(&mut context), Poll::Ready(())));
        }
        assert!(lock(&cancellation.state.waiters).is_empty());
    }
}
