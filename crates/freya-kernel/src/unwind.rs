//! Panic isolation for plugin and event-handler code.
//!
//! The kernel calls code it does not own: factories, plugin load and stop
//! hooks, and event handlers. A panic in any of those paths must fail the
//! caller's operation or dispatch, not poison the kernel lock state or unwind
//! through a supervisor. The helpers here wrap one call or one future and
//! report a unit [`PanicPayload`] instead of the panic value, so caller data
//! captured in a panic message can never be copied into a [`KernelError`].
//!
//! [`KernelError`]: crate::KernelError

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::task::{Context, Poll};

/// The fact that a plugin callback or handler panicked.
///
/// The payload is intentionally discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanicPayload;

/// Runs one synchronous callback and converts a panic into [`PanicPayload`].
pub(crate) fn catch_sync<T>(callback: impl FnOnce() -> T) -> Result<T, PanicPayload> {
    catch_unwind(AssertUnwindSafe(callback)).map_err(|_payload| PanicPayload)
}

/// Wraps a future so a panic while it is polled becomes an output value.
///
/// The future is boxed because polling it through [`Pin`] after
/// [`Pin::new_unchecked`] would require unsafe code; a boxed future is already
/// pinned and the wrapper itself is [`Unpin`].
pub(crate) struct CatchUnwind<F> {
    future: Pin<Box<F>>,
}

impl<F: Future> CatchUnwind<F> {
    /// Wraps `future`.
    pub(crate) fn new(future: F) -> Self {
        Self {
            future: Box::pin(future),
        }
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, PanicPayload>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match catch_unwind(AssertUnwindSafe(|| this.future.as_mut().poll(context))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_payload) => Poll::Ready(Err(PanicPayload)),
        }
    }
}

impl<F> std::fmt::Debug for CatchUnwind<F> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CatchUnwind")
    }
}
