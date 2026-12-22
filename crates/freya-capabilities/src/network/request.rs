//! Network request and response values exchanged at the transport seam.

use std::time::Duration;

use super::error::{NetworkError, NetworkErrorCode};
use super::host::NetworkHost;

/// One host-scoped network request with an opaque bounded payload.
///
/// The request names an exact [`NetworkHost`] and carries no scheme, port,
/// path, credential or endpoint setting: transport configuration belongs to
/// the replaceable [`NetworkTransport`](super::NetworkTransport) backend. The
/// payload is opaque bytes to the capability adapter; a request may select a
/// positive timeout up to the adapter's configured maximum, otherwise the
/// adapter's default timeout applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkRequest {
    host: NetworkHost,
    payload: Vec<u8>,
    timeout: Option<Duration>,
}

impl NetworkRequest {
    /// Creates a request for one exact host with an opaque payload.
    ///
    /// Payload size is checked by the network adapter against its configured
    /// limit before the transport runs.
    pub fn new(host: NetworkHost, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            host,
            payload: payload.into(),
            timeout: None,
        }
    }

    /// Returns the exact host this request targets.
    pub fn host(&self) -> &NetworkHost {
        &self.host
    }

    /// Returns the opaque request payload bytes.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Returns the explicitly selected timeout, when one was set.
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Selects an explicit positive request timeout.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidRequest`] when `timeout` is zero.
    /// Whether the timeout is within the adapter's configured maximum is
    /// checked when the request is sent.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, NetworkError> {
        if timeout.is_zero() {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidRequest,
                "a network request timeout of zero refuses every call",
            ));
        }
        self.timeout = Some(timeout);
        Ok(self)
    }
}

/// One bounded response payload returned by a network transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkResponse {
    payload: Vec<u8>,
}

impl NetworkResponse {
    /// Creates a response carrying opaque payload bytes.
    pub fn new(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            payload: payload.into(),
        }
    }

    /// Returns the response payload bytes.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Consumes the response into its payload bytes.
    pub fn into_payload(self) -> Vec<u8> {
        self.payload
    }
}
