//! Stable structured errors returned by the process capability adapter.

use std::fmt;

/// Stable classification of a process capability adapter failure.
///
/// Every variant has an uppercase `PROCESS_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses an authority, allowlist, argument, sandbox, quota, deadline
/// or spawn failure into an unclassified string or a weaker unconfined run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessErrorCode {
    /// The configured process limits, executable allowlist, working directory
    /// or host environment are unusable or cannot be enforced.
    InvalidConfig,
    /// An app package identity or app instance identity is not a valid
    /// namespace identity.
    InvalidIdentity,
    /// A process request, program name, timeout or operational argument is
    /// malformed or out of bounds.
    InvalidRequest,
    /// A process argument is empty, contains control bytes or includes a
    /// parent path traversal segment, or the argument list exceeds the
    /// configured limits.
    ArgumentDenied,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different subject or approved program set.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// The requested program key is not in the host-configured executable
    /// allowlist or is not approved for this access.
    ExecutableDenied,
    /// The caller requested OS sandbox isolation that this adapter cannot
    /// guarantee.
    SandboxUnavailable,
    /// The process exceeded a stdout or stderr byte quota and was terminated.
    OutputLimitExceeded,
    /// The process exceeded its deadline and was terminated.
    Timeout,
    /// The process was cancelled through the host cancellation token and was
    /// terminated.
    Cancelled,
    /// The configured executable could not be spawned.
    SpawnFailed,
    /// Reading process output, waiting for the child or reaping it failed.
    IoFailed,
    /// The adapter could not allocate an authority identity or otherwise
    /// perform the operation.
    Unavailable,
}

impl ProcessErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "PROCESS_INVALID_CONFIG",
            Self::InvalidIdentity => "PROCESS_INVALID_IDENTITY",
            Self::InvalidRequest => "PROCESS_INVALID_REQUEST",
            Self::ArgumentDenied => "PROCESS_ARGUMENT_DENIED",
            Self::AccessDenied => "PROCESS_ACCESS_DENIED",
            Self::Revoked => "PROCESS_REVOKED",
            Self::ExecutableDenied => "PROCESS_EXECUTABLE_DENIED",
            Self::SandboxUnavailable => "PROCESS_SANDBOX_UNAVAILABLE",
            Self::OutputLimitExceeded => "PROCESS_OUTPUT_LIMIT_EXCEEDED",
            Self::Timeout => "PROCESS_TIMEOUT",
            Self::Cancelled => "PROCESS_CANCELLED",
            Self::SpawnFailed => "PROCESS_SPAWN_FAILED",
            Self::IoFailed => "PROCESS_IO_FAILED",
            Self::Unavailable => "PROCESS_UNAVAILABLE",
        }
    }
}

impl fmt::Display for ProcessErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured process capability adapter failure.
///
/// A message names the failed rule or operation and never includes captured
/// stdout/stderr bytes or host environment values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessError {
    code: ProcessErrorCode,
    message: String,
}

impl ProcessError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: ProcessErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> ProcessErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ProcessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ProcessError {}
