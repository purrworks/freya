//! Stable Lua host failures and their classifications.

use std::fmt;

/// The stable classification of a [`LuaHostError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LuaHostErrorCode {
    /// A package name, version, entry point or path is invalid.
    PackageInvalid,
    /// A requested realm configuration cannot be enforced.
    InvalidConfig,
    /// The realm has been closed and rejects new invocations.
    RealmClosed,
    /// The realm terminated because a resource limit was exceeded.
    RealmFailed,
    /// A value could not be represented by [`HostValue`](crate::HostValue).
    ValueInvalid,
    /// A value exceeded a configured depth, item or string limit.
    ValueLimitExceeded,
    /// A Lua callback returned an error or raised a runtime error.
    CallbackFailed,
    /// The instruction budget of a realm was exhausted.
    InstructionLimit,
    /// The memory budget of a realm was exhausted.
    MemoryLimit,
    /// The caller's cancellation token was signalled.
    Cancelled,
    /// No host dispatcher or host operation is available for this invocation.
    HostUnavailable,
    /// A host capability operation failed.
    HostFailed,
    /// The bounded realm command queue is full.
    QueueFull,
    /// A callback identifier is not registered in the realm.
    CallbackNotFound,
    /// A registration was attempted outside package loading.
    RegistrationClosed,
    /// A registration name or schema is invalid.
    RegistrationInvalid,
    /// Reading a package entry file failed.
    Io,
    /// An internal invariant of the Lua host failed.
    Internal,
}

impl LuaHostErrorCode {
    /// Returns the stable spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PackageInvalid => "PACKAGE_INVALID",
            Self::InvalidConfig => "INVALID_CONFIG",
            Self::RealmClosed => "REALM_CLOSED",
            Self::RealmFailed => "REALM_FAILED",
            Self::ValueInvalid => "VALUE_INVALID",
            Self::ValueLimitExceeded => "VALUE_LIMIT_EXCEEDED",
            Self::CallbackFailed => "CALLBACK_FAILED",
            Self::InstructionLimit => "INSTRUCTION_LIMIT",
            Self::MemoryLimit => "MEMORY_LIMIT",
            Self::Cancelled => "CANCELLED",
            Self::HostUnavailable => "HOST_UNAVAILABLE",
            Self::HostFailed => "HOST_FAILED",
            Self::QueueFull => "QUEUE_FULL",
            Self::CallbackNotFound => "CALLBACK_NOT_FOUND",
            Self::RegistrationClosed => "REGISTRATION_CLOSED",
            Self::RegistrationInvalid => "REGISTRATION_INVALID",
            Self::Io => "IO",
            Self::Internal => "INTERNAL",
        }
    }
}

impl fmt::Display for LuaHostErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured failure from the Lua host.
///
/// The code is stable and is what callers branch on; the message is for a
/// person. A callback failure never contains a Lua function, table or state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaHostError {
    code: LuaHostErrorCode,
    message: String,
}

impl LuaHostError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: LuaHostErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable classification.
    pub const fn code(&self) -> LuaHostErrorCode {
        self.code
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for LuaHostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for LuaHostError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_stable_spellings() {
        assert_eq!(LuaHostErrorCode::RealmClosed.as_str(), "REALM_CLOSED");
        assert_eq!(LuaHostErrorCode::ValueInvalid.as_str(), "VALUE_INVALID");
        assert_eq!(
            LuaHostErrorCode::InstructionLimit.as_str(),
            "INSTRUCTION_LIMIT"
        );
    }

    #[test]
    fn an_error_exposes_its_code_and_message() {
        let error = LuaHostError::new(LuaHostErrorCode::CallbackFailed, "boom");
        assert_eq!(error.code(), LuaHostErrorCode::CallbackFailed);
        assert_eq!(error.message(), "boom");
        assert!(error.to_string().contains("CALLBACK_FAILED"));
    }
}
