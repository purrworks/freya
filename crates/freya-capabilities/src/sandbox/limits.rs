//! Bounded argument, output and deadline limits for the sandbox adapter.

use std::time::Duration;

use super::error::{SandboxError, SandboxErrorCode};

const DEFAULT_MAX_ARGUMENTS: usize = 64;
const DEFAULT_MAX_ARGUMENT_BYTES: usize = 8192;
const DEFAULT_MAX_STDOUT_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_STDERR_BYTES: usize = 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(300);

/// Global argument, output and deadline bounds enforced by one sandbox
/// adapter.
///
/// Every bound is explicit and non-zero. A zero argument, output or timeout
/// bound, or a maximum timeout below the default timeout, is rejected when
/// constructed instead of being silently ignored. A request may select a
/// tighter timeout up to `max_timeout`; requests without an explicit timeout
/// use `default_timeout`, so no sandbox operation runs without a deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandboxLimits {
    max_arguments: usize,
    max_argument_bytes: usize,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    default_timeout: Duration,
    max_timeout: Duration,
}

impl SandboxLimits {
    /// Default maximum number of arguments one request may carry.
    pub const DEFAULT_MAX_ARGUMENTS: usize = DEFAULT_MAX_ARGUMENTS;

    /// Default maximum total UTF-8 byte length of all arguments in one
    /// request.
    pub const DEFAULT_MAX_ARGUMENT_BYTES: usize = DEFAULT_MAX_ARGUMENT_BYTES;

    /// Default maximum captured stdout bytes.
    pub const DEFAULT_MAX_STDOUT_BYTES: usize = DEFAULT_MAX_STDOUT_BYTES;

    /// Default maximum captured stderr bytes.
    pub const DEFAULT_MAX_STDERR_BYTES: usize = DEFAULT_MAX_STDERR_BYTES;

    /// Default sandbox deadline used when a request selects no timeout.
    pub const DEFAULT_TIMEOUT: Duration = DEFAULT_TIMEOUT;

    /// Default maximum timeout a request may select.
    pub const DEFAULT_MAX_TIMEOUT: Duration = DEFAULT_MAX_TIMEOUT;

    /// Creates validated sandbox limits.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] when any count, byte bound
    /// or timeout is zero, or when `default_timeout` is greater than
    /// `max_timeout`.
    pub fn new(
        max_arguments: usize,
        max_argument_bytes: usize,
        max_stdout_bytes: usize,
        max_stderr_bytes: usize,
        default_timeout: Duration,
        max_timeout: Duration,
    ) -> Result<Self, SandboxError> {
        let limits = Self {
            max_arguments,
            max_argument_bytes,
            max_stdout_bytes,
            max_stderr_bytes,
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
    /// Returns [`SandboxErrorCode::InvalidConfig`] when any count, byte bound
    /// or timeout is zero, or when `default_timeout` is greater than
    /// `max_timeout`.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if self.max_arguments == 0
            || self.max_argument_bytes == 0
            || self.max_stdout_bytes == 0
            || self.max_stderr_bytes == 0
        {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidConfig,
                "sandbox argument, argument byte, stdout and stderr limits must all be greater than zero",
            ));
        }
        if self.default_timeout.is_zero() || self.max_timeout.is_zero() {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidConfig,
                "sandbox default and maximum timeouts must both be greater than zero",
            ));
        }
        if self.default_timeout > self.max_timeout {
            return Err(SandboxError::new(
                SandboxErrorCode::InvalidConfig,
                "sandbox default timeout must not exceed the maximum timeout",
            ));
        }
        Ok(())
    }

    /// Returns the maximum number of arguments in one request.
    pub const fn max_arguments(&self) -> usize {
        self.max_arguments
    }

    /// Returns the maximum total UTF-8 byte length of all arguments.
    pub const fn max_argument_bytes(&self) -> usize {
        self.max_argument_bytes
    }

    /// Returns the maximum captured stdout bytes.
    pub const fn max_stdout_bytes(&self) -> usize {
        self.max_stdout_bytes
    }

    /// Returns the maximum captured stderr bytes.
    pub const fn max_stderr_bytes(&self) -> usize {
        self.max_stderr_bytes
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

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_arguments: DEFAULT_MAX_ARGUMENTS,
            max_argument_bytes: DEFAULT_MAX_ARGUMENT_BYTES,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: DEFAULT_MAX_TIMEOUT,
        }
    }
}
