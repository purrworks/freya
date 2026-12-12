//! Stable runtime failures.

use std::fmt;

use freya_kernel::KernelError;
use freya_lua_host::LuaHostError;

/// The stable classification of a [`RuntimeError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeErrorCode {
    /// The requested app instance is not registered or has stopped.
    InstanceNotFound,
    /// The instance exists but no longer accepts work.
    InstanceStopped,
    /// No run with that identity is active.
    RunNotFound,
    /// The run was cancelled by its caller.
    RunCancelled,
    /// A package, command or argument is invalid.
    InvalidArgument,
    /// A Lua package callback or realm failed.
    LuaFailed,
    /// The kernel rejected an operation.
    KernelFailed,
    /// The model provider failed.
    ProviderFailed,
    /// A tool could not be found or failed.
    ToolFailed,
    /// A runtime event could not be emitted.
    EventFailed,
}

impl RuntimeErrorCode {
    /// Returns the stable spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstanceNotFound => "INSTANCE_NOT_FOUND",
            Self::InstanceStopped => "INSTANCE_STOPPED",
            Self::RunNotFound => "RUN_NOT_FOUND",
            Self::RunCancelled => "RUN_CANCELLED",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::LuaFailed => "LUA_FAILED",
            Self::KernelFailed => "KERNEL_FAILED",
            Self::ProviderFailed => "PROVIDER_FAILED",
            Self::ToolFailed => "TOOL_FAILED",
            Self::EventFailed => "EVENT_FAILED",
        }
    }
}

impl fmt::Display for RuntimeErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured runtime failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeError {
    code: RuntimeErrorCode,
    message: String,
}

impl RuntimeError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: RuntimeErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable classification.
    pub const fn code(&self) -> RuntimeErrorCode {
        self.code
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for RuntimeError {}

impl From<KernelError> for RuntimeError {
    fn from(error: KernelError) -> Self {
        Self::new(RuntimeErrorCode::KernelFailed, error.to_string())
    }
}

impl From<LuaHostError> for RuntimeError {
    fn from(error: LuaHostError) -> Self {
        Self::new(RuntimeErrorCode::LuaFailed, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::InstanceStopped.as_str(),
            "INSTANCE_STOPPED"
        );
        assert_eq!(RuntimeErrorCode::RunCancelled.as_str(), "RUN_CANCELLED");
    }
}
