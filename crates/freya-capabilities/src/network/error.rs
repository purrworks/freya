//! Stable structured errors returned by the network capability adapter.

use std::fmt;

/// Stable classification of a network capability adapter failure.
///
/// Every variant has an uppercase `NETWORK_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses an authority, allowlist, bound, deadline or transport
/// failure into an unclassified string or an unenforced operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkErrorCode {
    /// The configured network limits are unusable or cannot be enforced.
    InvalidConfig,
    /// An app package identity or app instance identity is not a valid
    /// namespace identity.
    InvalidIdentity,
    /// A host is not a valid exact lowercase hostname without a scheme, port,
    /// path or wildcard.
    InvalidHost,
    /// A network request, timeout, allowlist issuance or operational argument
    /// is malformed or out of bounds.
    InvalidRequest,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different subject or host allowlist.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// The requested exact host is not in the access authority's approved host
    /// allowlist.
    HostDenied,
    /// The request payload exceeds the configured maximum request size.
    RequestTooLarge,
    /// The transport response payload exceeds the configured maximum response
    /// size.
    ResponseTooLarge,
    /// A network operation exceeded its deadline.
    Timeout,
    /// A network operation was cancelled through the host cancellation token.
    Cancelled,
    /// A deadline was requested but neither the transport nor a configured
    /// timer can enforce it.
    TimeoutUnenforced,
    /// No transport backend is configured for this adapter.
    TransportUnavailable,
    /// The configured transport backend reported a structured failure.
    TransportFailed,
    /// The adapter could not allocate an authority identity or otherwise
    /// perform the operation.
    Unavailable,
}

impl NetworkErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "NETWORK_INVALID_CONFIG",
            Self::InvalidIdentity => "NETWORK_INVALID_IDENTITY",
            Self::InvalidHost => "NETWORK_INVALID_HOST",
            Self::InvalidRequest => "NETWORK_INVALID_REQUEST",
            Self::AccessDenied => "NETWORK_ACCESS_DENIED",
            Self::Revoked => "NETWORK_REVOKED",
            Self::HostDenied => "NETWORK_HOST_DENIED",
            Self::RequestTooLarge => "NETWORK_REQUEST_TOO_LARGE",
            Self::ResponseTooLarge => "NETWORK_RESPONSE_TOO_LARGE",
            Self::Timeout => "NETWORK_TIMEOUT",
            Self::Cancelled => "NETWORK_CANCELLED",
            Self::TimeoutUnenforced => "NETWORK_TIMEOUT_UNENFORCED",
            Self::TransportUnavailable => "NETWORK_TRANSPORT_UNAVAILABLE",
            Self::TransportFailed => "NETWORK_TRANSPORT_FAILED",
            Self::Unavailable => "NETWORK_UNAVAILABLE",
        }
    }
}

impl fmt::Display for NetworkErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured network capability adapter failure.
///
/// A message names the failed rule or operation and never includes request or
/// response payload bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkError {
    code: NetworkErrorCode,
    message: String,
}

impl NetworkError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: NetworkErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> NetworkErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for NetworkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for NetworkError {}
