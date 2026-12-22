//! Host-supplied cancellation and deadline source for provider calls.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use freya_kernel::Cancellation;

/// A timer seam for provider call deadlines.
///
/// `freya-capabilities` owns no async runtime or reactor. The composition root
/// that runs provider futures supplies a timer backed by its executor (the
/// runtime's Tokio host executor), while tests supply a deterministic timer.
/// The returned future is polled on the provider caller's executor and must
/// resolve after `duration`.
pub trait ProviderTimer: Send + Sync {
    /// Returns a future that resolves after `duration` has elapsed.
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

/// Host-owned controls applied to calls of every resolved provider.
///
/// Both controls are optional and explicit. Without a cancellation token no
/// call is cancelled by the capability layer; without a timer a deadline can
/// only be enforced by an adapter that declares
/// [`ProviderAdapter::enforces_timeouts`](super::ProviderAdapter::enforces_timeouts).
/// A deadline configured for an adapter that cannot enforce it fails
/// resolution instead of being silently ignored.
#[derive(Clone, Default)]
pub struct ProviderCallControl {
    cancellation: Option<Cancellation>,
    timer: Option<Arc<dyn ProviderTimer>>,
}

impl ProviderCallControl {
    /// Creates a control set with no cancellation token and no timer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Shares a cooperative cancellation token with every resolved provider.
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Supplies the timer used to enforce configured provider deadlines.
    pub fn with_timer(mut self, timer: Arc<dyn ProviderTimer>) -> Self {
        self.timer = Some(timer);
        self
    }

    /// Returns the configured cancellation token, when present.
    pub fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }

    /// Returns the configured timer, when present.
    pub fn timer(&self) -> Option<&dyn ProviderTimer> {
        self.timer.as_deref()
    }

    pub(crate) fn timer_handle(&self) -> Option<&Arc<dyn ProviderTimer>> {
        self.timer.as_ref()
    }
}

impl fmt::Debug for ProviderCallControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderCallControl")
            .field(
                "cancelled",
                &self.cancellation.as_ref().map(Cancellation::is_cancelled),
            )
            .field("has_cancellation", &self.cancellation.is_some())
            .field("has_timer", &self.timer.is_some())
            .finish()
    }
}
