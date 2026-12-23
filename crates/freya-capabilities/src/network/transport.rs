//! Replaceable transport, timer and per-call context seams for networking.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use freya_kernel::Cancellation;

use super::error::NetworkError;
use super::request::{NetworkRequest, NetworkResponse};

/// A timer seam for network request deadlines.
///
/// `freya-capabilities` owns no async runtime or reactor. The composition root
/// supplies a timer backed by its executor, while tests supply a deterministic
/// timer. The returned future is polled on the network caller's executor and
/// must resolve after `duration`.
pub trait NetworkTimer: Send + Sync {
    /// Returns a future that resolves after `duration` has elapsed.
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

/// Per-call bounds and cancellation passed to a configured transport.
///
/// The capability adapter always validates these values before creating the
/// context. A transport should observe the timeout, cancellation token and
/// response byte bound so it can stop its own I/O early; the adapter still
/// enforces the bound and deadline for a transport that does not.
#[derive(Clone)]
pub struct NetworkTransportCall {
    timeout: Duration,
    max_response_bytes: usize,
    cancellation: Option<Cancellation>,
}

impl NetworkTransportCall {
    pub(crate) fn new(
        timeout: Duration,
        max_response_bytes: usize,
        cancellation: Option<Cancellation>,
    ) -> Self {
        Self {
            timeout,
            max_response_bytes,
            cancellation,
        }
    }

    /// Returns the effective deadline duration for this call.
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the maximum response payload size in bytes.
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Returns the host cancellation token, when present.
    pub fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }
}

impl fmt::Debug for NetworkTransportCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NetworkTransportCall")
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("has_cancellation", &self.cancellation.is_some())
            .field(
                "cancelled",
                &self.cancellation.as_ref().map(Cancellation::is_cancelled),
            )
            .finish()
    }
}

/// Replaceable network transport backend.
///
/// The transport owns endpoints, protocol, TLS and connection pooling; none of
/// those settings appear in [`NetworkRequest`] or in the capability adapter's
/// authority tokens. A host composition provides a real implementation later;
/// this crate ships no HTTP/TLS dependency, so an adapter without a configured
/// transport fails every authorized request with
/// [`NetworkErrorCode::TransportUnavailable`](super::NetworkErrorCode::TransportUnavailable)
/// instead of silently using unconfined networking.
///
/// A transport that enforces the call timeout itself returns `true` from
/// [`NetworkTransport::enforces_timeouts`]. A transport that returns `false`
/// relies on the adapter's [`NetworkTimer`]; a configured adapter without a
/// timer rejects the call with
/// [`NetworkErrorCode::TimeoutUnenforced`](super::NetworkErrorCode::TimeoutUnenforced)
/// rather than issuing an unbounded request. Implementations must observe the
/// call cancellation token when they can stop work early and must return a
/// structured [`NetworkError`] such as
/// [`NetworkErrorCode::TransportFailed`](super::NetworkErrorCode::TransportFailed)
/// on failure.
#[async_trait]
pub trait NetworkTransport: Send + Sync {
    /// Whether this transport enforces call deadlines itself.
    fn enforces_timeouts(&self) -> bool {
        false
    }

    /// Executes one authorized, host-allowlisted request.
    ///
    /// The request payload and host have already been checked by the adapter.
    /// The adapter enforces `call.max_response_bytes()` after this returns even
    /// when the transport reports an oversized response.
    async fn send(
        &self,
        request: NetworkRequest,
        call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError>;
}
