//! Cooperative cancellation for kernel drains.
//!
//! A [`Cancellation`] is a shared token rather than a timer. The kernel does
//! not own an executor or a clock, so a supervisor that has its own deadline
//! cancels this token when that deadline expires. Waiting code registers a
//! [`Waker`] and is woken exactly once on cancellation; nothing polls a flag
//! in a loop.
//!
//! Cancellation is cooperative and observable only at the wait points the
//! kernel documents. It never interrupts a running cleanup callback.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

/// A cloneable cancellation signal shared by a supervisor and one or more
/// kernel operations.
///
/// Every clone observes the same state. Calling [`Cancellation::cancel`] is
/// idempotent and wakes the registered waiter, so a caller that has already
/// registered interest does not need to poll [`Cancellation::is_cancelled`].
/// The token owns one waiter slot, which is enough because the kernel drives
/// one drain wait per token; use a distinct token for concurrent operations.
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    state: Arc<CancellationState>,
}

impl Cancellation {
    /// Creates an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the token cancelled and wakes the current waiter, if any.
    ///
    /// A later registration observes the cancelled state immediately; the
    /// wake is not lost when cancellation and registration race.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        let waker = lock(&self.state.waiter).take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Returns whether this token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// Returns a future that completes when the token is cancelled.
    ///
    /// The future is cancellation safe: dropping it before completion does
    /// not consume the signal, and a later wait still observes a cancelled
    /// token. The token stores one waiter slot, so use one token per
    /// concurrent wait; registering a new waiter replaces the previous one.
    pub fn cancelled(&self) -> CancellationWait {
        CancellationWait {
            state: Arc::clone(&self.state),
        }
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        *lock(&self.state.waiter) = Some(waker.clone());
    }
}

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    waiter: Mutex<Option<Waker>>,
}

/// The future returned by [`Cancellation::cancelled`].
pub struct CancellationWait {
    state: Arc<CancellationState>,
}

impl Future for CancellationWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut waiter = lock(&self.state.waiter);
        if self.state.cancelled.load(Ordering::Acquire) {
            *waiter = None;
            return Poll::Ready(());
        }

        *waiter = Some(context.waker().clone());
        if self.state.cancelled.load(Ordering::Acquire) {
            *waiter = None;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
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
}
