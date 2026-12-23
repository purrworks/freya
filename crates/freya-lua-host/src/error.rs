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
    /// A Lua UI view callback raised an error or returned an invalid value.
    UiViewFailed,
    /// A Lua UI action callback raised an error or returned an invalid value.
    UiActionFailed,
    /// The instruction budget of a realm was exhausted.
    InstructionLimit,
    /// The memory budget of a realm was exhausted.
    MemoryLimit,
    /// The caller's cancellation token was signalled.
    Cancelled,
    /// An async operation is not valid in the current state.
    AsyncState,
    /// A stream handle is closed or ended.
    StreamClosed,
    /// No host dispatcher or host operation is available for this invocation.
    HostUnavailable,
    /// A host capability operation failed.
    HostFailed,
    /// The host rejected taking steer input for a run, such as a missing
    /// run, app instance or plugin identity, a foreign or terminal run, a
    /// cancelling or rejected run, or a run owned by a stopped instance.
    RunInputRejected,
    /// An interaction request or response was rejected by the host, such as a
    /// missing caller binding, an unknown, foreign, stale or stopped app
    /// instance, an inactive plugin activation generation, a full pending
    /// table, an invalid or oversized prompt or response payload, or an
    /// unknown, forged, foreign, stale, revoked, terminal or already answered
    /// response token.
    InteractionRejected,
    /// A pending interaction waiter was resolved without a decision because
    /// the request was revoked or its run, plugin activation or app instance
    /// lifecycle ended first.
    InteractionCancelled,
    /// The guarded tool dispatcher rejected a call because the tool is not
    /// registered or is no longer active in the target app instance.
    ToolNotFound,
    /// The guarded tool dispatcher denied a call because the caller lacks a
    /// host-approved tool-call grant, its identity does not match a live
    /// activation, or the activation authority was revoked.
    ToolDenied,
    /// The guarded tool dispatcher rejected tool arguments that do not match
    /// the tool's declared input schema or that are not a JSON object.
    ToolInvalidArguments,
    /// An authorized tool call failed while executing the tool.
    ToolFailed,
    /// The bounded realm command queue is full.
    QueueFull,
    /// A callback identifier is not registered in the realm.
    CallbackNotFound,
    /// A UI view callback identifier is not registered in the realm.
    UiViewNotFound,
    /// A UI action callback identifier is not registered in the realm.
    UiActionNotFound,
    /// A `freya.ui.asset` lookup was rejected: the caller binding is missing,
    /// foreign, stale or stopped, the asset name is malformed or oversized,
    /// the caller lacks a host-approved `local_asset` capability grant, or the
    /// lookup was cancelled.
    UiAssetRejected,
    /// A scoped live event emission was rejected: the caller binding is
    /// missing, foreign, stale or stopped, the selected scope or mode is
    /// invalid or closed, or the host rejected the dispatch.
    EventRejected,
    /// A prompt-section collection or backend-hook invocation was rejected by
    /// the host, such as an invalid or oversized request, a malformed
    /// contribution or hook decision, or a protocol count or size bound.
    ExtensionRejected,
    /// A Lua service call was rejected before the provider callback ran: the
    /// caller binding is missing, foreign, stale or stopped, the service name
    /// is invalid, the caller package did not declare the dependency, the
    /// service is absent or its provider generation is stale, or the call
    /// targeted the caller's own realm.
    ServiceRejected,
    /// An authorized Lua service callback failed while executing.
    ServiceFailed,
    /// A job operation was rejected before any work became reachable: the
    /// caller binding is missing, foreign, stale or stopped, a job id is
    /// unknown, forged, foreign, cross-instance, revoked or terminal for an
    /// operation that requires its live owner, the label or input is invalid
    /// or oversized, or the work callback is invalid.
    JobRejected,
    /// A job submission exceeded the owning app instance's active job
    /// capacity.
    JobFull,
    /// A job operation named a job identity the runtime does not hold in its
    /// retained active or terminal job table.
    JobNotFound,
    /// A job waiter was settled without a terminal result because the job was
    /// cancelled or its plugin activation or app instance lifecycle ended.
    JobCancelled,
    /// The runtime could not start or supervise the job work itself.
    JobFailed,
    /// No host storage backend is configured or usable for app-private
    /// storage, so the operation failed closed with `STORAGE_UNAVAILABLE`.
    StorageUnavailable,
    /// An app-private storage operation was rejected before or by the storage
    /// backend: the caller binding is missing, foreign, stale, stopped or
    /// cancelled, the exact storage capability is undeclared, denied or
    /// revoked, the scope, key, prefix, argument or limit is invalid, a path
    /// escape or key conflict was detected or a configured quota was exceeded.
    StorageRejected,
    /// An app-private storage operation failed in the storage backend, such as
    /// invalid persisted storage data or a failed atomic write or stop
    /// cleanup.
    StorageFailed,
    /// No host network backend, transport, timer or usable configuration is
    /// available for a network request, so the operation failed closed with
    /// `NETWORK_UNAVAILABLE`.
    NetworkUnavailable,
    /// A network operation was rejected before or by the network backend: the
    /// caller binding is missing, foreign, stale, stopped or cancelled, the
    /// exact host capability is undeclared, denied or revoked, the host,
    /// payload, timeout or argument is invalid or out of bounds, or the
    /// response exceeds its bound.
    NetworkRejected,
    /// A network backend operation failed while executing, such as a transport
    /// failure or an exceeded request deadline.
    NetworkFailed,
    /// No host process backend or usable process policy is available for a
    /// process run, or the caller required an OS sandbox boundary the backend
    /// cannot enforce, so the operation failed closed with
    /// `PROCESS_UNAVAILABLE`.
    ProcessUnavailable,
    /// A process operation was rejected before or by the process backend: the
    /// caller binding is missing, foreign, stale, stopped or cancelled, the
    /// process capability is undeclared, denied or revoked, the program,
    /// arguments, timeout or sandbox requirement is invalid or out of bounds,
    /// the program is not allowlisted or the output exceeds its quota.
    ProcessRejected,
    /// A process backend operation failed while executing, such as a spawn,
    /// I/O or deadline failure.
    ProcessFailed,
    /// A registration was attempted outside package loading.
    RegistrationClosed,
    /// A registration name or schema is invalid.
    RegistrationInvalid,
    /// A package-local Lua module could not be found under the bounded
    /// package module root.
    ModuleNotFound,
    /// A module name, module source or module loading configuration is
    /// invalid.
    ModuleInvalid,
    /// A module name or resolved module target escaped the bounded package
    /// module root.
    ModulePathEscape,
    /// Loading package-local Lua modules formed a `require` cycle.
    ModuleCycle,
    /// A package-local Lua module failed to load or execute.
    ModuleFailed,
    /// A package-local Lua module exceeded a configured module limit such as
    /// the source byte limit or the maximum nested `require` depth.
    ModuleLimitExceeded,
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
            Self::UiViewFailed => "UI_VIEW_FAILED",
            Self::UiActionFailed => "UI_ACTION_FAILED",
            Self::InstructionLimit => "INSTRUCTION_LIMIT",
            Self::MemoryLimit => "MEMORY_LIMIT",
            Self::Cancelled => "CANCELLED",
            Self::AsyncState => "ASYNC_STATE",
            Self::StreamClosed => "STREAM_CLOSED",
            Self::HostUnavailable => "HOST_UNAVAILABLE",
            Self::HostFailed => "HOST_FAILED",
            Self::RunInputRejected => "RUN_INPUT_REJECTED",
            Self::InteractionRejected => "INTERACTION_REJECTED",
            Self::InteractionCancelled => "INTERACTION_CANCELLED",
            Self::ToolNotFound => "TOOL_NOT_FOUND",
            Self::ToolDenied => "TOOL_DENIED",
            Self::ToolInvalidArguments => "TOOL_INVALID_ARGUMENTS",
            Self::ToolFailed => "TOOL_FAILED",
            Self::QueueFull => "QUEUE_FULL",
            Self::CallbackNotFound => "CALLBACK_NOT_FOUND",
            Self::UiViewNotFound => "UI_VIEW_NOT_FOUND",
            Self::UiActionNotFound => "UI_ACTION_NOT_FOUND",
            Self::UiAssetRejected => "UI_ASSET_REJECTED",
            Self::EventRejected => "EVENT_REJECTED",
            Self::ExtensionRejected => "EXTENSION_REJECTED",
            Self::ServiceRejected => "SERVICE_REJECTED",
            Self::ServiceFailed => "SERVICE_FAILED",
            Self::JobRejected => "JOB_REJECTED",
            Self::JobFull => "JOB_FULL",
            Self::JobNotFound => "JOB_NOT_FOUND",
            Self::JobCancelled => "JOB_CANCELLED",
            Self::JobFailed => "JOB_FAILED",
            Self::StorageUnavailable => "STORAGE_UNAVAILABLE",
            Self::StorageRejected => "STORAGE_REJECTED",
            Self::StorageFailed => "STORAGE_FAILED",
            Self::NetworkUnavailable => "NETWORK_UNAVAILABLE",
            Self::NetworkRejected => "NETWORK_REJECTED",
            Self::NetworkFailed => "NETWORK_FAILED",
            Self::ProcessUnavailable => "PROCESS_UNAVAILABLE",
            Self::ProcessRejected => "PROCESS_REJECTED",
            Self::ProcessFailed => "PROCESS_FAILED",
            Self::RegistrationClosed => "REGISTRATION_CLOSED",
            Self::RegistrationInvalid => "REGISTRATION_INVALID",
            Self::ModuleNotFound => "MODULE_NOT_FOUND",
            Self::ModuleInvalid => "MODULE_INVALID",
            Self::ModulePathEscape => "MODULE_PATH_ESCAPE",
            Self::ModuleCycle => "MODULE_CYCLE",
            Self::ModuleFailed => "MODULE_FAILED",
            Self::ModuleLimitExceeded => "MODULE_LIMIT_EXCEEDED",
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
        assert_eq!(LuaHostErrorCode::AsyncState.as_str(), "ASYNC_STATE");
        assert_eq!(LuaHostErrorCode::StreamClosed.as_str(), "STREAM_CLOSED");
    }

    #[test]
    fn ui_error_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::UiViewNotFound.as_str(),
            "UI_VIEW_NOT_FOUND"
        );
        assert_eq!(
            LuaHostErrorCode::UiActionNotFound.as_str(),
            "UI_ACTION_NOT_FOUND"
        );
        assert_eq!(LuaHostErrorCode::UiViewFailed.as_str(), "UI_VIEW_FAILED");
        assert_eq!(
            LuaHostErrorCode::UiActionFailed.as_str(),
            "UI_ACTION_FAILED"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::UiViewFailed, "broken tree").to_string(),
            "[UI_VIEW_FAILED] broken tree"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::UiActionNotFound, "missing action").to_string(),
            "[UI_ACTION_NOT_FOUND] missing action"
        );
        assert_eq!(
            LuaHostErrorCode::UiAssetRejected.as_str(),
            "UI_ASSET_REJECTED"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::UiAssetRejected, "foreign asset").to_string(),
            "[UI_ASSET_REJECTED] foreign asset"
        );
    }

    #[test]
    fn tool_dispatch_codes_have_stable_spellings() {
        assert_eq!(LuaHostErrorCode::ToolNotFound.as_str(), "TOOL_NOT_FOUND");
        assert_eq!(LuaHostErrorCode::ToolDenied.as_str(), "TOOL_DENIED");
        assert_eq!(
            LuaHostErrorCode::ToolInvalidArguments.as_str(),
            "TOOL_INVALID_ARGUMENTS"
        );
        assert_eq!(LuaHostErrorCode::ToolFailed.as_str(), "TOOL_FAILED");
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::ToolDenied, "no grant").to_string(),
            "[TOOL_DENIED] no grant"
        );
    }

    #[test]
    fn run_input_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::RunInputRejected.as_str(),
            "RUN_INPUT_REJECTED"
        );
        assert_eq!(
            LuaHostErrorCode::RunInputRejected.to_string(),
            "RUN_INPUT_REJECTED"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::RunInputRejected, "stale run").to_string(),
            "[RUN_INPUT_REJECTED] stale run"
        );
    }

    #[test]
    fn interaction_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::InteractionRejected.as_str(),
            "INTERACTION_REJECTED"
        );
        assert_eq!(
            LuaHostErrorCode::InteractionCancelled.as_str(),
            "INTERACTION_CANCELLED"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::InteractionRejected, "stale binding").to_string(),
            "[INTERACTION_REJECTED] stale binding"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::InteractionCancelled, "revoked").to_string(),
            "[INTERACTION_CANCELLED] revoked"
        );
    }

    #[test]
    fn scoped_event_codes_have_stable_spellings() {
        assert_eq!(LuaHostErrorCode::EventRejected.as_str(), "EVENT_REJECTED");
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::EventRejected, "foreign scope").to_string(),
            "[EVENT_REJECTED] foreign scope"
        );
    }

    #[test]
    fn job_codes_have_stable_spellings() {
        assert_eq!(LuaHostErrorCode::JobRejected.as_str(), "JOB_REJECTED");
        assert_eq!(LuaHostErrorCode::JobFull.as_str(), "JOB_FULL");
        assert_eq!(LuaHostErrorCode::JobNotFound.as_str(), "JOB_NOT_FOUND");
        assert_eq!(LuaHostErrorCode::JobCancelled.as_str(), "JOB_CANCELLED");
        assert_eq!(LuaHostErrorCode::JobFailed.as_str(), "JOB_FAILED");
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::JobRejected, "foreign job").to_string(),
            "[JOB_REJECTED] foreign job"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::JobCancelled, "revoked").to_string(),
            "[JOB_CANCELLED] revoked"
        );
    }

    #[test]
    fn storage_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::StorageUnavailable.as_str(),
            "STORAGE_UNAVAILABLE"
        );
        assert_eq!(
            LuaHostErrorCode::StorageRejected.as_str(),
            "STORAGE_REJECTED"
        );
        assert_eq!(LuaHostErrorCode::StorageFailed.as_str(), "STORAGE_FAILED");
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::StorageRejected, "denied").to_string(),
            "[STORAGE_REJECTED] denied"
        );
    }

    #[test]
    fn network_and_process_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::NetworkUnavailable.as_str(),
            "NETWORK_UNAVAILABLE"
        );
        assert_eq!(
            LuaHostErrorCode::NetworkRejected.as_str(),
            "NETWORK_REJECTED"
        );
        assert_eq!(LuaHostErrorCode::NetworkFailed.as_str(), "NETWORK_FAILED");
        assert_eq!(
            LuaHostErrorCode::ProcessUnavailable.as_str(),
            "PROCESS_UNAVAILABLE"
        );
        assert_eq!(
            LuaHostErrorCode::ProcessRejected.as_str(),
            "PROCESS_REJECTED"
        );
        assert_eq!(LuaHostErrorCode::ProcessFailed.as_str(), "PROCESS_FAILED");
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::NetworkRejected, "denied").to_string(),
            "[NETWORK_REJECTED] denied"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::ProcessFailed, "failed").to_string(),
            "[PROCESS_FAILED] failed"
        );
    }

    #[test]
    fn module_loader_codes_have_stable_spellings() {
        assert_eq!(
            LuaHostErrorCode::ModuleNotFound.as_str(),
            "MODULE_NOT_FOUND"
        );
        assert_eq!(LuaHostErrorCode::ModuleInvalid.as_str(), "MODULE_INVALID");
        assert_eq!(
            LuaHostErrorCode::ModulePathEscape.as_str(),
            "MODULE_PATH_ESCAPE"
        );
        assert_eq!(LuaHostErrorCode::ModuleCycle.as_str(), "MODULE_CYCLE");
        assert_eq!(LuaHostErrorCode::ModuleFailed.as_str(), "MODULE_FAILED");
        assert_eq!(
            LuaHostErrorCode::ModuleLimitExceeded.as_str(),
            "MODULE_LIMIT_EXCEEDED"
        );
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::ModuleCycle, "module `a` cycles").to_string(),
            "[MODULE_CYCLE] module `a` cycles"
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
