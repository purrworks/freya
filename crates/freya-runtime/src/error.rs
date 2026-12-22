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
    /// No run with that identity is active for an operation that requires
    /// one.
    ///
    /// Run event subscriptions also return this when the run is unknown to
    /// this runtime or its closed event stream was evicted from bounded
    /// retention, and emitting a run event for an unknown, foreign or terminal
    /// run returns it because no active run record remains. Run input
    /// interaction calls that reject a specific target use
    /// [`RuntimeErrorCode::RunInputRejected`] instead.
    RunNotFound,
    /// The run was cancelled by its caller before its result was published.
    RunCancelled,
    /// A steer input was rejected because the target run is unknown or owned
    /// by another app instance, is `Cancelling` or in a terminal state, its
    /// bounded input queue is full, or its input value exceeds the runtime
    /// value limits. Also reported when dequeuing input targets an unknown,
    /// foreign, mismatched or inactive run.
    RunInputRejected,
    /// A package manifest, host profile, command, argument or protocol DTO
    /// is invalid, such as an empty or oversized identifier, label or bounded
    /// setting value.
    InvalidArgument,
    /// A package manifest failed strict `manifest/v1` parsing or validation,
    /// such as unknown or duplicate fields, wrong value types, malformed
    /// identifiers, duplicate or conflicting service declarations, invalid
    /// capability requests, unauthorized UI slots, invalid config schema
    /// shapes or an unavailable package root or entry file.
    ManifestInvalid,
    /// A package manifest declared an unsupported manifest schema, host API,
    /// capability declaration, engine or UI protocol version.
    ManifestUnsupported,
    /// A package manifest entry path was absolute, traversed above the package
    /// root or resolved outside the package root through a symlink or other
    /// path resolution.
    ManifestPathEscape,
    /// A configured package root is missing, unreadable, not a directory, a
    /// symlink or otherwise unusable for discovery.
    PackageRootInvalid,
    /// A discovered package violates the repository package layout: a package
    /// root contains a stray file or symlink, a package directory is missing
    /// `app.toml`, contains a symlink or unsupported entry, declares a
    /// non-`.lua` entry, or contains an unreadable or syntactically invalid
    /// Lua source.
    PackageLayoutInvalid,
    /// Two discovered packages declare the same package id.
    PackageDuplicate,
    /// A lookup or launch named a package id that no discovered package root
    /// declares.
    PackageNotFound,
    /// A plugin or skill package was requested as a launchable app, or a skill
    /// package was pulled into an app bundle as code despite having no skill
    /// runtime.
    PackageNotLaunchable,
    /// An app bundle could not be assembled from the discovered packages: a
    /// required service has no provider or multiple providers, a dependency
    /// refers to another app, or a required-service dependency graph contains
    /// a cycle.
    PackageBundleInvalid,
    /// A host profile, profile store operation or encoded profile document
    /// failed `profile/v1` validation, such as a duplicate profile id, an
    /// invalid profile name or model selection, an unknown or foreign
    /// app-scoped setting key, a setting value with the wrong kind or beyond
    /// the runtime value limits, unknown or malformed encoded fields or a
    /// duplicate app settings block.
    ProfileInvalid,
    /// An encoded profile document or profile schema declared an unsupported
    /// `profile/v1` schema version.
    ProfileUnsupported,
    /// A profile store lookup, selection, update or removal named a profile
    /// identity the store does not hold.
    ProfileNotFound,
    /// The file-backed profile configuration adapter could not read, write or
    /// atomically replace its profile document, or the configured profile path
    /// is unusable.
    ProfileIo,
    /// A UI view tree failed `ui/v1` schema or limit validation.
    UiTreeInvalid,
    /// A host local UI asset registration or removal was rejected: an invalid
    /// or oversized lookup name, a duplicate name for one live activation, an
    /// unknown name, zero or oversized pixel dimensions, RGBA bytes that do
    /// not exactly match `width * height * 4`, or the per-instance live asset
    /// capacity.
    UiAssetInvalid,
    /// A UI action token was unknown, revoked, cross-instance, stale or not
    /// authorized for the live instance and active plugin.
    UiActionRejected,
    /// An authorized UI action failed while invoking its Lua callback.
    UiActionFailed,
    /// A prompt-section or backend-hook request or contribution was rejected:
    /// an invalid request name or mode, a count or size bound over the
    /// extension protocol limit, or a callback returning a malformed
    /// contribution or hook decision.
    ExtensionRejected,
    /// A capability request was declared but no host-approved effective grant
    /// covers it, or the caller identity or capability broker is unavailable.
    CapabilityDenied,
    /// A tool refused an authorized call through its own policy rather than a
    /// broker capability grant.
    ToolDenied,
    /// The caller's cancellation token or run cancellation was signalled
    /// before the operation dispatched or before its result was published.
    Cancelled,
    /// A capability check or approval referenced a capability the caller did
    /// not declare in its package manifest or configuration.
    CapabilityUndeclared,
    /// A capability check, approval or declaration referenced a subject whose
    /// grants were revoked by unload, reload, stop or explicit revocation.
    CapabilityRevoked,
    /// A Lua package callback or realm failed.
    LuaFailed,
    /// The kernel rejected an operation.
    KernelFailed,
    /// The model provider failed.
    ProviderFailed,
    /// A tool could not be found or failed.
    ToolFailed,
    /// A runtime event could not be emitted, including a kernel event
    /// dispatch failure, publishing a transient run event to a cancelling run
    /// or stopped owning instance, or a closed or exhausted run event stream.
    EventFailed,
    /// An interaction request or response was rejected: the caller binding is
    /// unknown, foreign, stale or stopped, the pending table is full, a
    /// response token is unknown, forged, foreign, stale, revoked, terminal or
    /// already answered, or a prompt or response payload violates the runtime
    /// value limits.
    InteractionRejected,
    /// A pending interaction waiter was resolved without a decision because
    /// the request was revoked or its run, plugin activation or app instance
    /// lifecycle ended first.
    InteractionCancelled,
    /// A durable event log entry failed `eventlog/v1` validation, such as an
    /// unknown or transient kind, an invalid label, a non-finite or oversized
    /// payload, a zero, duplicate, out-of-order or missing sequence, a
    /// duplicate or non-monotonic event identity, or a corrupted or torn log
    /// record.
    EventLogInvalid,
    /// Stored or encoded event log data declared an event log schema version
    /// other than the supported `eventlog/v1` contract.
    EventLogUnsupported,
    /// The event log storage boundary could not be opened, read or written,
    /// including an unusable storage root or an unavailable backing store.
    EventLogUnavailable,
    /// Appending or recovering an event log entry exceeded a configured
    /// storage, stream, entry or sequence capacity quota.
    EventLogFull,
    /// A projection specification, envelope, snapshot or reducer state failed
    /// `projection/v1` validation, such as a foreign projection, instance or
    /// stream, an unsupported schema version, a mismatched or missing durable
    /// source event, an oversized or non-finite delta or state, a reducer
    /// failure or an exhausted revision space.
    ProjectionInvalid,
    /// A projection change requires rebuilding from the durable event log,
    /// such as an update arriving ahead of the next expected sequence or a
    /// durable stream that is not contiguous.
    ProjectionRequiresRebuild,
    /// A projection cursor or checkpoint does not belong to the projection's
    /// event stream or points past the durable stream's latest sequence.
    ProjectionCursorInvalid,
    /// A job submission or job operation was rejected: the caller binding is
    /// missing, foreign, stale, revoked or belongs to a stopped instance, a
    /// job identity is forged, foreign, cross-instance, revoked or in a state
    /// that forbids the operation, the label, input, result or failure exceeds
    /// the job/v1 bounds, or the job protocol attribute is invalid.
    JobRejected,
    /// A job submission exceeded the owning app instance's active job
    /// capacity.
    JobFull,
    /// A host job lookup, wait or cancellation named a job identity this
    /// runtime does not hold in its active or retained terminal job tables.
    JobNotFound,
    /// A job waiter was settled without a terminal result because the job was
    /// cancelled by its owner or because its plugin activation generation,
    /// app instance or runtime lifecycle ended first.
    JobCancelled,
    /// The runtime could not start or supervise job work, such as an
    /// unavailable host executor or a rejected worker spawn.
    JobFailed,
    /// App-private storage is unavailable: the runtime has no configured
    /// storage backend, or the configured backend reports an unusable storage
    /// root or configuration.
    StorageUnavailable,
    /// An app-private storage operation was rejected before or by the storage
    /// backend: the caller binding is missing, foreign, stale, stopped or
    /// cancelled, the exact `CapabilityRequest::Storage(scope)` grant is
    /// undeclared, denied or revoked, the key, prefix, argument, namespace or
    /// scope is invalid, a path escape or key conflict was detected or a
    /// configured storage quota was exceeded.
    StorageRejected,
    /// An app-private storage backend operation failed, such as malformed or
    /// corrupted persisted storage data or a failed storage lifecycle cleanup.
    StorageFailed,
    /// Network access is unavailable: the runtime has no configured network
    /// backend, or the configured backend reports an unusable configuration,
    /// transport, deadline enforcement or unavailable operation.
    NetworkUnavailable,
    /// A network operation was rejected before or by the network backend: the
    /// caller binding is missing, foreign, stale, stopped or cancelled, the
    /// exact `CapabilityRequest::Network(host)` grant is undeclared, denied or
    /// revoked, the host, payload, timeout or argument is malformed or out of
    /// bounds, the host is not approved for the issued access or the response
    /// exceeds its bound.
    NetworkRejected,
    /// A network backend operation failed while executing, such as a transport
    /// failure or an exceeded request deadline.
    NetworkFailed,
    /// Process execution is unavailable: the runtime has no configured process
    /// backend, the configured backend reports an unusable policy or
    /// configuration, or the request requires an OS sandbox boundary the
    /// backend cannot enforce.
    ProcessUnavailable,
    /// A process operation was rejected before or by the process backend: the
    /// caller binding is missing, foreign, stale, stopped or cancelled, the
    /// `CapabilityRequest::Process` grant is undeclared, denied or revoked,
    /// the program, arguments, timeout or sandbox requirement is invalid or out
    /// of bounds, the program is not allowlisted or the output exceeds its
    /// quota.
    ProcessRejected,
    /// A process backend operation failed while executing, such as a spawn,
    /// I/O or deadline failure.
    ProcessFailed,
    /// A structured diagnostic `freya.log` record was rejected before it
    /// entered the runtime log sink: the Rust-attached caller binding is
    /// missing, foreign, unknown, stopped or inactive, a run identity is
    /// foreign or terminal, or the runtime log sequence space is exhausted.
    LogRejected,
    /// The bounded runtime structured log sink is full and rejected a new
    /// record instead of silently dropping an accepted record. Draining or
    /// clearing records frees capacity.
    LogFull,
    /// A package reload was rejected because the replacement package does not
    /// match the mounted instance and package position: a different app or
    /// plugin identity, a plugin that is not mounted as a private plugin of
    /// the instance, a missing or changed dependency contract, a duplicate
    /// service provider or a required-service cycle. The current generation
    /// stays active and untouched. A non-`AppManaged` trust mode rejects with
    /// [`RuntimeErrorCode::InvalidArgument`] and a wrong manifest kind with
    /// [`RuntimeErrorCode::PackageNotLaunchable`].
    ReloadRejected,
    /// A reload is already in progress for the target package in this app
    /// instance, so the concurrent request failed closed without touching the
    /// current generation.
    ReloadPending,
    /// A local package installation source or staged package tree violated
    /// the installation contract: an unavailable or overlapping source root,
    /// a symlink, non-UTF-8 or hidden entry, unsupported file (such as a
    /// native module, bytecode file or rockspec), invalid manifest or Lua
    /// source, escaped entry path or an exceeded file, directory, byte, path
    /// or depth limit.
    PackageInstallInvalid,
    /// A package installation conflicted with an existing package: the
    /// package id is already installed and the replace policy rejects or does
    /// not allow the incoming version, or the store-owned target directory is
    /// occupied by an unmanaged entry.
    PackageInstallConflict,
    /// A package store lookup or uninstall named a package id the configured
    /// package root does not contain.
    PackageInstallNotFound,
    /// A package store could not stage, copy, atomically commit, roll back or
    /// clean up an installation, an uninstall or its mutation lock.
    PackageInstallFailed,
    /// No host-approved LuaRocks runner was configured, or the configured
    /// runner reported that no approved local tool or source is available.
    /// LuaRocks installation fails closed before any staging side effect.
    LuaRocksUnavailable,
    /// A LuaRocks request or a runner-materialized tree was rejected: a
    /// malformed request, unsupported native module, bytecode, rockspec or
    /// layout entry, symlink, path escape or an exceeded bound.
    LuaRocksRejected,
    /// A LuaRocks runner reported that materializing the package exceeded its
    /// deadline.
    LuaRocksTimeout,
    /// A LuaRocks runner reported that materializing the package was
    /// cancelled before completion.
    LuaRocksCancelled,
    /// A LuaRocks runner reported that its host authority was revoked or its
    /// access was denied.
    LuaRocksRevoked,
    /// A LuaRocks runner failed while materializing a package, returned
    /// oversized output or encountered an I/O error during staging or
    /// layout mapping.
    LuaRocksFailed,
}

impl RuntimeErrorCode {
    /// Returns the stable spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstanceNotFound => "INSTANCE_NOT_FOUND",
            Self::InstanceStopped => "INSTANCE_STOPPED",
            Self::RunNotFound => "RUN_NOT_FOUND",
            Self::RunCancelled => "RUN_CANCELLED",
            Self::RunInputRejected => "RUN_INPUT_REJECTED",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::ManifestInvalid => "MANIFEST_INVALID",
            Self::ManifestUnsupported => "MANIFEST_UNSUPPORTED",
            Self::ManifestPathEscape => "MANIFEST_PATH_ESCAPE",
            Self::PackageRootInvalid => "PACKAGE_ROOT_INVALID",
            Self::PackageLayoutInvalid => "PACKAGE_LAYOUT_INVALID",
            Self::PackageDuplicate => "PACKAGE_DUPLICATE",
            Self::PackageNotFound => "PACKAGE_NOT_FOUND",
            Self::PackageNotLaunchable => "PACKAGE_NOT_LAUNCHABLE",
            Self::PackageBundleInvalid => "PACKAGE_BUNDLE_INVALID",
            Self::ProfileInvalid => "PROFILE_INVALID",
            Self::ProfileUnsupported => "PROFILE_UNSUPPORTED",
            Self::ProfileNotFound => "PROFILE_NOT_FOUND",
            Self::ProfileIo => "PROFILE_IO",
            Self::UiTreeInvalid => "UI_TREE_INVALID",
            Self::UiAssetInvalid => "UI_ASSET_INVALID",
            Self::UiActionRejected => "UI_ACTION_REJECTED",
            Self::UiActionFailed => "UI_ACTION_FAILED",
            Self::ExtensionRejected => "EXTENSION_REJECTED",
            Self::CapabilityDenied => "CAPABILITY_DENIED",
            Self::CapabilityUndeclared => "CAPABILITY_UNDECLARED",
            Self::ToolDenied => "TOOL_DENIED",
            Self::Cancelled => "CANCELLED",
            Self::CapabilityRevoked => "CAPABILITY_REVOKED",
            Self::LuaFailed => "LUA_FAILED",
            Self::KernelFailed => "KERNEL_FAILED",
            Self::ProviderFailed => "PROVIDER_FAILED",
            Self::ToolFailed => "TOOL_FAILED",
            Self::EventFailed => "EVENT_FAILED",
            Self::InteractionRejected => "INTERACTION_REJECTED",
            Self::InteractionCancelled => "INTERACTION_CANCELLED",
            Self::EventLogInvalid => "EVENT_LOG_INVALID",
            Self::EventLogUnsupported => "EVENT_LOG_UNSUPPORTED",
            Self::EventLogUnavailable => "EVENT_LOG_UNAVAILABLE",
            Self::EventLogFull => "EVENT_LOG_FULL",
            Self::ProjectionInvalid => "PROJECTION_INVALID",
            Self::ProjectionRequiresRebuild => "PROJECTION_REQUIRES_REBUILD",
            Self::ProjectionCursorInvalid => "PROJECTION_CURSOR_INVALID",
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
            Self::LogRejected => "LOG_REJECTED",
            Self::LogFull => "LOG_FULL",
            Self::ReloadRejected => "RELOAD_REJECTED",
            Self::ReloadPending => "RELOAD_PENDING",
            Self::PackageInstallInvalid => "PACKAGE_INSTALL_INVALID",
            Self::PackageInstallConflict => "PACKAGE_INSTALL_CONFLICT",
            Self::PackageInstallNotFound => "PACKAGE_INSTALL_NOT_FOUND",
            Self::PackageInstallFailed => "PACKAGE_INSTALL_FAILED",
            Self::LuaRocksUnavailable => "LUAROCKS_UNAVAILABLE",
            Self::LuaRocksRejected => "LUAROCKS_REJECTED",
            Self::LuaRocksTimeout => "LUAROCKS_TIMEOUT",
            Self::LuaRocksCancelled => "LUAROCKS_CANCELLED",
            Self::LuaRocksRevoked => "LUAROCKS_REVOKED",
            Self::LuaRocksFailed => "LUAROCKS_FAILED",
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
        assert_eq!(RuntimeErrorCode::RunNotFound.as_str(), "RUN_NOT_FOUND");
        assert_eq!(
            RuntimeErrorCode::RunInputRejected.as_str(),
            "RUN_INPUT_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::RunInputRejected.to_string(),
            "RUN_INPUT_REJECTED"
        );
        assert_eq!(RuntimeErrorCode::EventFailed.as_str(), "EVENT_FAILED");
        assert_eq!(RuntimeErrorCode::EventFailed.to_string(), "EVENT_FAILED");
        assert_eq!(
            RuntimeErrorCode::InvalidArgument.as_str(),
            "INVALID_ARGUMENT"
        );
        assert_eq!(RuntimeErrorCode::UiTreeInvalid.as_str(), "UI_TREE_INVALID");
        assert_eq!(
            RuntimeErrorCode::UiTreeInvalid.to_string(),
            "UI_TREE_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::UiActionRejected.as_str(),
            "UI_ACTION_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::UiActionRejected.to_string(),
            "UI_ACTION_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::UiActionFailed.as_str(),
            "UI_ACTION_FAILED"
        );
        assert_eq!(
            RuntimeErrorCode::UiActionFailed.to_string(),
            "UI_ACTION_FAILED"
        );
        assert_eq!(
            RuntimeErrorCode::UiAssetInvalid.as_str(),
            "UI_ASSET_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::UiAssetInvalid.to_string(),
            "UI_ASSET_INVALID"
        );
    }

    #[test]
    fn interaction_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::InteractionRejected.as_str(),
            "INTERACTION_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::InteractionRejected.to_string(),
            "INTERACTION_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::InteractionCancelled.as_str(),
            "INTERACTION_CANCELLED"
        );
        assert_eq!(
            RuntimeErrorCode::InteractionCancelled.to_string(),
            "INTERACTION_CANCELLED"
        );
    }

    #[test]
    fn tool_dispatch_codes_have_stable_spellings() {
        assert_eq!(RuntimeErrorCode::ToolDenied.as_str(), "TOOL_DENIED");
        assert_eq!(RuntimeErrorCode::ToolDenied.to_string(), "TOOL_DENIED");
        assert_eq!(RuntimeErrorCode::Cancelled.as_str(), "CANCELLED");
        assert_eq!(RuntimeErrorCode::Cancelled.to_string(), "CANCELLED");
        assert_eq!(RuntimeErrorCode::ToolFailed.as_str(), "TOOL_FAILED");
    }

    #[test]
    fn manifest_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::ManifestInvalid.as_str(),
            "MANIFEST_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ManifestInvalid.to_string(),
            "MANIFEST_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ManifestUnsupported.as_str(),
            "MANIFEST_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::ManifestUnsupported.to_string(),
            "MANIFEST_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::ManifestPathEscape.as_str(),
            "MANIFEST_PATH_ESCAPE"
        );
        assert_eq!(
            RuntimeErrorCode::ManifestPathEscape.to_string(),
            "MANIFEST_PATH_ESCAPE"
        );
    }

    #[test]
    fn package_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::PackageRootInvalid.as_str(),
            "PACKAGE_ROOT_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::PackageLayoutInvalid.as_str(),
            "PACKAGE_LAYOUT_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::PackageDuplicate.as_str(),
            "PACKAGE_DUPLICATE"
        );
        assert_eq!(
            RuntimeErrorCode::PackageDuplicate.to_string(),
            "PACKAGE_DUPLICATE"
        );
        assert_eq!(
            RuntimeErrorCode::PackageNotFound.as_str(),
            "PACKAGE_NOT_FOUND"
        );
        assert_eq!(
            RuntimeErrorCode::PackageNotLaunchable.as_str(),
            "PACKAGE_NOT_LAUNCHABLE"
        );
        assert_eq!(
            RuntimeErrorCode::PackageNotLaunchable.to_string(),
            "PACKAGE_NOT_LAUNCHABLE"
        );
        assert_eq!(
            RuntimeErrorCode::PackageBundleInvalid.as_str(),
            "PACKAGE_BUNDLE_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::PackageBundleInvalid.to_string(),
            "PACKAGE_BUNDLE_INVALID"
        );
    }

    #[test]
    fn profile_codes_have_stable_spellings() {
        assert_eq!(RuntimeErrorCode::ProfileInvalid.as_str(), "PROFILE_INVALID");
        assert_eq!(
            RuntimeErrorCode::ProfileInvalid.to_string(),
            "PROFILE_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ProfileUnsupported.as_str(),
            "PROFILE_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::ProfileUnsupported.to_string(),
            "PROFILE_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::ProfileNotFound.as_str(),
            "PROFILE_NOT_FOUND"
        );
        assert_eq!(
            RuntimeErrorCode::ProfileNotFound.to_string(),
            "PROFILE_NOT_FOUND"
        );
        assert_eq!(RuntimeErrorCode::ProfileIo.as_str(), "PROFILE_IO");
        assert_eq!(RuntimeErrorCode::ProfileIo.to_string(), "PROFILE_IO");
    }

    #[test]
    fn event_log_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::EventLogInvalid.as_str(),
            "EVENT_LOG_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::EventLogInvalid.to_string(),
            "EVENT_LOG_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::EventLogUnsupported.as_str(),
            "EVENT_LOG_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::EventLogUnsupported.to_string(),
            "EVENT_LOG_UNSUPPORTED"
        );
        assert_eq!(
            RuntimeErrorCode::EventLogUnavailable.as_str(),
            "EVENT_LOG_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::EventLogUnavailable.to_string(),
            "EVENT_LOG_UNAVAILABLE"
        );
        assert_eq!(RuntimeErrorCode::EventLogFull.as_str(), "EVENT_LOG_FULL");
        assert_eq!(RuntimeErrorCode::EventLogFull.to_string(), "EVENT_LOG_FULL");
    }

    #[test]
    fn projection_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::ProjectionInvalid.as_str(),
            "PROJECTION_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ProjectionInvalid.to_string(),
            "PROJECTION_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ProjectionRequiresRebuild.as_str(),
            "PROJECTION_REQUIRES_REBUILD"
        );
        assert_eq!(
            RuntimeErrorCode::ProjectionRequiresRebuild.to_string(),
            "PROJECTION_REQUIRES_REBUILD"
        );
        assert_eq!(
            RuntimeErrorCode::ProjectionCursorInvalid.as_str(),
            "PROJECTION_CURSOR_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::ProjectionCursorInvalid.to_string(),
            "PROJECTION_CURSOR_INVALID"
        );
    }

    #[test]
    fn job_codes_have_stable_spellings() {
        assert_eq!(RuntimeErrorCode::JobRejected.as_str(), "JOB_REJECTED");
        assert_eq!(RuntimeErrorCode::JobRejected.to_string(), "JOB_REJECTED");
        assert_eq!(RuntimeErrorCode::JobFull.as_str(), "JOB_FULL");
        assert_eq!(RuntimeErrorCode::JobFull.to_string(), "JOB_FULL");
        assert_eq!(RuntimeErrorCode::JobNotFound.as_str(), "JOB_NOT_FOUND");
        assert_eq!(RuntimeErrorCode::JobNotFound.to_string(), "JOB_NOT_FOUND");
        assert_eq!(RuntimeErrorCode::JobCancelled.as_str(), "JOB_CANCELLED");
        assert_eq!(RuntimeErrorCode::JobCancelled.to_string(), "JOB_CANCELLED");
        assert_eq!(RuntimeErrorCode::JobFailed.as_str(), "JOB_FAILED");
        assert_eq!(RuntimeErrorCode::JobFailed.to_string(), "JOB_FAILED");
    }

    #[test]
    fn reload_codes_have_stable_spellings() {
        assert_eq!(RuntimeErrorCode::ReloadRejected.as_str(), "RELOAD_REJECTED");
        assert_eq!(
            RuntimeErrorCode::ReloadRejected.to_string(),
            "RELOAD_REJECTED"
        );
        assert_eq!(RuntimeErrorCode::ReloadPending.as_str(), "RELOAD_PENDING");
        assert_eq!(
            RuntimeErrorCode::ReloadPending.to_string(),
            "RELOAD_PENDING"
        );
    }

    #[test]
    fn install_and_luarocks_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::PackageInstallInvalid.as_str(),
            "PACKAGE_INSTALL_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallInvalid.to_string(),
            "PACKAGE_INSTALL_INVALID"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallConflict.as_str(),
            "PACKAGE_INSTALL_CONFLICT"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallConflict.to_string(),
            "PACKAGE_INSTALL_CONFLICT"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallNotFound.as_str(),
            "PACKAGE_INSTALL_NOT_FOUND"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallNotFound.to_string(),
            "PACKAGE_INSTALL_NOT_FOUND"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallFailed.as_str(),
            "PACKAGE_INSTALL_FAILED"
        );
        assert_eq!(
            RuntimeErrorCode::PackageInstallFailed.to_string(),
            "PACKAGE_INSTALL_FAILED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksUnavailable.as_str(),
            "LUAROCKS_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksUnavailable.to_string(),
            "LUAROCKS_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksRejected.as_str(),
            "LUAROCKS_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksRejected.to_string(),
            "LUAROCKS_REJECTED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksTimeout.as_str(),
            "LUAROCKS_TIMEOUT"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksTimeout.to_string(),
            "LUAROCKS_TIMEOUT"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksCancelled.as_str(),
            "LUAROCKS_CANCELLED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksCancelled.to_string(),
            "LUAROCKS_CANCELLED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksRevoked.as_str(),
            "LUAROCKS_REVOKED"
        );
        assert_eq!(
            RuntimeErrorCode::LuaRocksRevoked.to_string(),
            "LUAROCKS_REVOKED"
        );
        assert_eq!(RuntimeErrorCode::LuaRocksFailed.as_str(), "LUAROCKS_FAILED");
        assert_eq!(
            RuntimeErrorCode::LuaRocksFailed.to_string(),
            "LUAROCKS_FAILED"
        );
    }

    #[test]
    fn storage_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::StorageUnavailable.as_str(),
            "STORAGE_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::StorageRejected.as_str(),
            "STORAGE_REJECTED"
        );
        assert_eq!(RuntimeErrorCode::StorageFailed.as_str(), "STORAGE_FAILED");
        assert_eq!(
            RuntimeError::new(RuntimeErrorCode::StorageRejected, "denied").to_string(),
            "[STORAGE_REJECTED] denied"
        );
    }

    #[test]
    fn network_and_process_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::NetworkUnavailable.as_str(),
            "NETWORK_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::NetworkRejected.as_str(),
            "NETWORK_REJECTED"
        );
        assert_eq!(RuntimeErrorCode::NetworkFailed.as_str(), "NETWORK_FAILED");
        assert_eq!(
            RuntimeErrorCode::ProcessUnavailable.as_str(),
            "PROCESS_UNAVAILABLE"
        );
        assert_eq!(
            RuntimeErrorCode::ProcessRejected.as_str(),
            "PROCESS_REJECTED"
        );
        assert_eq!(RuntimeErrorCode::ProcessFailed.as_str(), "PROCESS_FAILED");
        assert_eq!(
            RuntimeError::new(RuntimeErrorCode::NetworkRejected, "denied").to_string(),
            "[NETWORK_REJECTED] denied"
        );
        assert_eq!(
            RuntimeError::new(RuntimeErrorCode::ProcessUnavailable, "unavailable").to_string(),
            "[PROCESS_UNAVAILABLE] unavailable"
        );
    }

    #[test]
    fn log_codes_have_stable_spellings() {
        assert_eq!(RuntimeErrorCode::LogRejected.as_str(), "LOG_REJECTED");
        assert_eq!(RuntimeErrorCode::LogRejected.to_string(), "LOG_REJECTED");
        assert_eq!(RuntimeErrorCode::LogFull.as_str(), "LOG_FULL");
        assert_eq!(RuntimeErrorCode::LogFull.to_string(), "LOG_FULL");
        assert_eq!(
            RuntimeError::new(RuntimeErrorCode::LogFull, "full").to_string(),
            "[LOG_FULL] full"
        );
    }

    #[test]
    fn capability_codes_have_stable_spellings() {
        assert_eq!(
            RuntimeErrorCode::CapabilityDenied.as_str(),
            "CAPABILITY_DENIED"
        );
        assert_eq!(
            RuntimeErrorCode::CapabilityDenied.to_string(),
            "CAPABILITY_DENIED"
        );
        assert_eq!(
            RuntimeErrorCode::CapabilityUndeclared.as_str(),
            "CAPABILITY_UNDECLARED"
        );
        assert_eq!(
            RuntimeErrorCode::CapabilityUndeclared.to_string(),
            "CAPABILITY_UNDECLARED"
        );
        assert_eq!(
            RuntimeErrorCode::CapabilityRevoked.as_str(),
            "CAPABILITY_REVOKED"
        );
        assert_eq!(
            RuntimeErrorCode::CapabilityRevoked.to_string(),
            "CAPABILITY_REVOKED"
        );
    }
}
