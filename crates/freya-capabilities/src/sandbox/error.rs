//! Stable structured errors returned by the sandbox capability adapter.

use std::fmt;

/// Stable classification of a sandbox capability adapter failure.
///
/// Every variant has an uppercase `SANDBOX_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses an authority, scope, path, host, enforcement, limit,
/// deadline or backend failure into an unclassified string or a weaker
/// unconfined execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxErrorCode {
    /// The configured sandbox limits, policy, executable allowlist, working
    /// directory or host environment are unusable or cannot be enforced.
    InvalidConfig,
    /// An app package identity or app instance identity is not a valid
    /// namespace identity.
    InvalidIdentity,
    /// A sandbox request, program name, timeout or operational argument is
    /// malformed or out of bounds.
    InvalidRequest,
    /// A sandbox path is empty, relative, contains traversal, names the
    /// filesystem root, contains control bytes, wildcards or is otherwise not
    /// a confined host-resolved path.
    InvalidPath,
    /// A sandbox argument is empty, contains control bytes or includes a
    /// parent path traversal segment, or the argument list exceeds the
    /// configured limits.
    ArgumentDenied,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different subject or approved resource scope.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// The requested program key is not in the host-configured executable
    /// allowlist or is not approved for this access.
    ProgramDenied,
    /// The requested filesystem scope is not in the host-configured or
    /// access-approved read/write allowlist.
    PathDenied,
    /// The requested exact network host is not in the host-configured or
    /// access-approved host allowlist.
    HostDenied,
    /// No enforcing sandbox backend is configured, or the requested
    /// enforcement boundary is unavailable.
    SandboxUnavailable,
    /// The configured backend guarantees a weaker enforcement boundary than
    /// the request requires; the request fails closed instead of downgrading.
    EnforcementUnsupported,
    /// The sandbox operation exceeded a stdout or stderr byte quota.
    OutputLimitExceeded,
    /// The sandbox operation exceeded its deadline.
    Timeout,
    /// The sandbox operation was cancelled through the host cancellation
    /// token.
    Cancelled,
    /// The configured execution backend reported a structured execution
    /// failure.
    ExecutionFailed,
    /// The adapter could not allocate an authority identity or otherwise
    /// perform the operation.
    Unavailable,
}

impl SandboxErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "SANDBOX_INVALID_CONFIG",
            Self::InvalidIdentity => "SANDBOX_INVALID_IDENTITY",
            Self::InvalidRequest => "SANDBOX_INVALID_REQUEST",
            Self::InvalidPath => "SANDBOX_INVALID_PATH",
            Self::ArgumentDenied => "SANDBOX_ARGUMENT_DENIED",
            Self::AccessDenied => "SANDBOX_ACCESS_DENIED",
            Self::Revoked => "SANDBOX_REVOKED",
            Self::ProgramDenied => "SANDBOX_PROGRAM_DENIED",
            Self::PathDenied => "SANDBOX_PATH_DENIED",
            Self::HostDenied => "SANDBOX_HOST_DENIED",
            Self::SandboxUnavailable => "SANDBOX_UNAVAILABLE",
            Self::EnforcementUnsupported => "SANDBOX_ENFORCEMENT_UNSUPPORTED",
            Self::OutputLimitExceeded => "SANDBOX_OUTPUT_LIMIT_EXCEEDED",
            Self::Timeout => "SANDBOX_TIMEOUT",
            Self::Cancelled => "SANDBOX_CANCELLED",
            Self::ExecutionFailed => "SANDBOX_EXECUTION_FAILED",
            Self::Unavailable => "SANDBOX_ADAPTER_UNAVAILABLE",
        }
    }
}

impl fmt::Display for SandboxErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured sandbox capability adapter failure.
///
/// A message names the failed rule or operation and never includes captured
/// stdout/stderr bytes or host environment values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxError {
    code: SandboxErrorCode,
    message: String,
}

impl SandboxError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: SandboxErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> SandboxErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for SandboxError {}
