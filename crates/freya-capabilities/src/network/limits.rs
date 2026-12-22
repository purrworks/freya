//! Bounded request, response and deadline limits for the network adapter.

use std::time::Duration;

use super::error::{NetworkError, NetworkErrorCode};

const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(300);

/// Global size and deadline bounds enforced by one network adapter.
///
/// Every bound is explicit and non-zero. A zero request or response bound, a
/// zero timeout or a maximum timeout below the default timeout is rejected when
/// constructed instead of being silently ignored. A request may select a
/// tighter timeout up to `max_timeout`; requests without an explicit timeout
/// use `default_timeout`, so no call runs without a bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkLimits {
    max_request_bytes: usize,
    max_response_bytes: usize,
    default_timeout: Duration,
    max_timeout: Duration,
}

impl NetworkLimits {
    /// Default maximum request payload size in bytes.
    pub const DEFAULT_MAX_REQUEST_BYTES: usize = DEFAULT_MAX_REQUEST_BYTES;

    /// Default maximum response payload size in bytes.
    pub const DEFAULT_MAX_RESPONSE_BYTES: usize = DEFAULT_MAX_RESPONSE_BYTES;

    /// Default deadline used when a request selects no timeout.
    pub const DEFAULT_TIMEOUT: Duration = DEFAULT_TIMEOUT;

    /// Default maximum timeout a request may select.
    pub const DEFAULT_MAX_TIMEOUT: Duration = DEFAULT_MAX_TIMEOUT;

    /// Creates validated network size and deadline limits.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidConfig`] when a byte bound or a
    /// timeout is zero, or when `default_timeout` is greater than `max_timeout`.
    pub fn new(
        max_request_bytes: usize,
        max_response_bytes: usize,
        default_timeout: Duration,
        max_timeout: Duration,
    ) -> Result<Self, NetworkError> {
        let limits = Self {
            max_request_bytes,
            max_response_bytes,
            default_timeout,
            max_timeout,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound can be enforced.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidConfig`] when a byte bound or a
    /// timeout is zero, or when `default_timeout` is greater than `max_timeout`.
    pub fn validate(&self) -> Result<(), NetworkError> {
        if self.max_request_bytes == 0 || self.max_response_bytes == 0 {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidConfig,
                "network request and response byte limits must both be greater than zero",
            ));
        }
        if self.default_timeout.is_zero() || self.max_timeout.is_zero() {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidConfig,
                "network default and maximum timeouts must both be greater than zero",
            ));
        }
        if self.default_timeout > self.max_timeout {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidConfig,
                "network default timeout must not exceed the maximum timeout",
            ));
        }
        Ok(())
    }

    /// Returns the maximum request payload size in bytes.
    pub const fn max_request_bytes(&self) -> usize {
        self.max_request_bytes
    }

    /// Returns the maximum response payload size in bytes.
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Returns the deadline used when a request selects no timeout.
    pub const fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Returns the maximum timeout a request may select.
    pub const fn max_timeout(&self) -> Duration {
        self.max_timeout
    }
}

impl Default for NetworkLimits {
    fn default() -> Self {
        Self {
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: DEFAULT_MAX_TIMEOUT,
        }
    }
}
