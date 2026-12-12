//! Stable kernel error codes and the structured error returned by service and
//! scope operations.

use std::error::Error;
use std::fmt;

use crate::dependency::DependencyStep;
use crate::event::DispatchMode;
use crate::id::{Generation, KernelName, OperationId, OwnerId, PluginId, ScopeId};
use crate::lifecycle::PluginState;

/// A stable, machine-readable classification for a [`KernelError`].
///
/// The [`as_str`](Self::as_str) spelling is part of the kernel's diagnostic
/// contract. It is suitable for logs, tests and adapter mappings; changing one
/// of these strings is a contract change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KernelErrorCode {
    /// The name is not registered anywhere reachable from the requesting
    /// scope.
    ServiceNotFound,
    /// A service with the requested name is visible, but its Rust type does
    /// not match the type named by the [`ServiceKey`](crate::ServiceKey).
    ServiceTypeMismatch,
    /// A service with the requested name exists in the same scope tree but is
    /// outside the requesting scope's visibility.
    ServiceOutsideScope,
    /// A service name is already visible to the scope and cannot be
    /// registered again without replacing the existing registration.
    DuplicateService,
    /// The scope has been closed and no longer accepts registrations or
    /// resolutions.
    ScopeClosed,
    /// The requested scope ID is not part of this scope tree, usually because
    /// the scope has already been closed or belongs to another tree.
    ScopeNotFound,
    /// A plugin attempted to resolve a service that its descriptor did not
    /// declare as a required or optional injection.
    UndeclaredService,
    /// A plugin attempted to publish a service that its descriptor did not
    /// declare in its `provides` list.
    ProvideNotDeclared,
    /// A required service was unavailable for an activation.
    ///
    /// The kernel no longer returns this code: a missing required service is
    /// reported as a [`PendingOperation`](crate::PendingOperation) with a
    /// [`PendingReason`](crate::PendingReason) instead of failing the
    /// operation. The code is retained as a stable classification so adapters
    /// that map kernel errors keep compiling and so a host-level policy can
    /// reuse it.
    DependencyUnavailable,
    /// The prospective dependency graph contains a strong cycle.
    DependencyCycle,
    /// A plugin declares itself as the provider of a service it requires.
    SelfDependency,
    /// A pending mount, reload or restart was cancelled before it published.
    OperationCancelled,
    /// A reload or restart is already pending for this plugin.
    ReloadAlreadyPending,
    /// An event was registered with a handler shape that does not match the
    /// dispatch mode fixed by its [`EventKey`](crate::EventKey).
    EventModeMismatch,
    /// An event handler failed in a mode where the failure stops dispatch.
    EventHandlerFailed,
    /// A nested event exceeded the reentrancy policy of its key.
    EventReentrancyLimit,
    /// An event dispatch stopped because its cancellation was signalled.
    EventDispatchCancelled,
    /// A registration, publication or subscription was attempted through a
    /// context whose generation is no longer current.
    StaleGeneration,
    /// A plugin with the same [`PluginId`] is already mounted or loading.
    DuplicatePlugin,
    /// A plugin's load step failed. The original failure is kept as the
    /// source error and cleanup failures are reported separately.
    PluginLoadFailed,
    /// A lifecycle or effect group operation was requested in a state that
    /// does not permit it.
    InvalidStateTransition,
    /// One or more asynchronous effect cleanups failed during drain.
    EffectDrainFailed,
    /// Plugin code panicked while the kernel was calling it.
    ///
    /// The panic payload is never copied into the error: it may contain
    /// sensitive data. Only the plugin identity, generation and lifecycle
    /// stage are reported.
    PluginPanicked,
    /// An event handler panicked during dispatch.
    ///
    /// The panic payload is never copied into the error. A notify chain
    /// applies its [`ObserverErrorPolicy`](crate::ObserverErrorPolicy); a
    /// transform or intercept chain stops and fails closed.
    EventHandlerPanicked,
    /// A cancellable reload or unload drain stopped because its cancellation
    /// token was signalled while registrations still had active leases.
    ///
    /// The kernel owns no timer, so this reports the caller's cancellation
    /// rather than a kernel deadline. The error carries the still-active
    /// lease count.
    DrainCancelled,
    /// A drain was not driven by this caller.
    ///
    /// Concurrent drains now wait for the driver and share its report, so this
    /// code is no longer returned for them. It remains the stable
    /// classification of the `Drop` safety net, which revokes remaining
    /// groups synchronously and records one diagnostic per group instead of
    /// running asynchronous cleanup.
    DrainSkipped,
    /// An adapter outside the kernel reported the failure.
    ///
    /// The error names the adapter and keeps that adapter's own stable code
    /// and message, so a caller can tell a package or host failure from a
    /// kernel invariant bug. This code never replaces a more specific kernel
    /// code the kernel itself can report.
    AdapterFailed,
    /// An internal kernel invariant failed. This code indicates a bug rather
    /// than a caller error.
    InternalStateError,
}

impl KernelErrorCode {
    /// Returns the stable uppercase spelling of this code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ServiceNotFound => "SERVICE_NOT_FOUND",
            Self::ServiceTypeMismatch => "SERVICE_TYPE_MISMATCH",
            Self::ServiceOutsideScope => "SERVICE_OUTSIDE_SCOPE",
            Self::DuplicateService => "DUPLICATE_SERVICE",
            Self::ScopeClosed => "SCOPE_CLOSED",
            Self::ScopeNotFound => "SCOPE_NOT_FOUND",
            Self::UndeclaredService => "UNDECLARED_SERVICE",
            Self::ProvideNotDeclared => "PROVIDE_NOT_DECLARED",
            Self::DependencyUnavailable => "DEPENDENCY_UNAVAILABLE",
            Self::DependencyCycle => "DEPENDENCY_CYCLE",
            Self::SelfDependency => "SELF_DEPENDENCY",
            Self::OperationCancelled => "OPERATION_CANCELLED",
            Self::ReloadAlreadyPending => "RELOAD_ALREADY_PENDING",
            Self::EventModeMismatch => "EVENT_MODE_MISMATCH",
            Self::EventHandlerFailed => "EVENT_HANDLER_FAILED",
            Self::EventReentrancyLimit => "EVENT_REENTRANCY_LIMIT",
            Self::EventDispatchCancelled => "EVENT_DISPATCH_CANCELLED",
            Self::StaleGeneration => "STALE_GENERATION",
            Self::DuplicatePlugin => "DUPLICATE_PLUGIN",
            Self::PluginLoadFailed => "PLUGIN_LOAD_FAILED",
            Self::InvalidStateTransition => "INVALID_STATE_TRANSITION",
            Self::EffectDrainFailed => "EFFECT_DRAIN_FAILED",
            Self::PluginPanicked => "PLUGIN_PANICKED",
            Self::EventHandlerPanicked => "EVENT_HANDLER_PANICKED",
            Self::DrainCancelled => "DRAIN_CANCELLED",
            Self::DrainSkipped => "DRAIN_SKIPPED",
            Self::AdapterFailed => "ADAPTER_FAILED",
            Self::InternalStateError => "INTERNAL_STATE_ERROR",
        }
    }
}

impl fmt::Display for KernelErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The lifecycle stage in which plugin code panicked.
///
/// The stage is stable diagnostic vocabulary. It deliberately does not carry
/// the panic payload or a backtrace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PanicStage {
    /// [`PluginFactory::create`](crate::PluginFactory::create) panicked.
    Create,
    /// [`Plugin::load`](crate::Plugin::load) panicked.
    Load,
    /// [`Plugin::stop`](crate::Plugin::stop) panicked.
    Stop,
    /// An effect's synchronous revoke callback panicked during unload or
    /// scope closure.
    Revoke,
}

impl PanicStage {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Load => "load",
            Self::Stop => "stop",
            Self::Revoke => "revoke",
        }
    }
}

impl fmt::Display for PanicStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The error returned by scoped service and scope operations.
///
/// Every variant carries a [`KernelErrorCode`] and enough structured context
/// to locate the failing operation. [`Display`](std::fmt::Display) includes the stable code and
/// the human-readable service, scope and type names. Type mismatches always
/// report the service name, the expected Rust type and the actual registered
/// Rust type.
///
/// A failed registration, replacement or unregistration leaves the existing
/// registration untouched. A failed resolution never removes a registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelError {
    /// No service with this name is visible from the requesting scope.
    ServiceNotFound {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: KernelName,
        /// The scope from which the service was requested.
        scope: ScopeId,
    },
    /// The visible service's Rust type differs from the requested key's type.
    ServiceTypeMismatch {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: KernelName,
        /// The Rust type named by the requesting key.
        expected: &'static str,
        /// The Rust type recorded when the service was registered.
        actual: &'static str,
        /// The scope from which the service was requested.
        scope: ScopeId,
    },
    /// The service exists in the tree but is outside the requesting scope's
    /// visibility.
    ServiceOutsideScope {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: KernelName,
        /// The scope from which the service was requested.
        requested_in: ScopeId,
        /// A scope where the service is registered.
        registered_in: ScopeId,
    },
    /// The service name is already visible to the scope.
    DuplicateService {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: KernelName,
        /// The scope where the new registration was attempted.
        requested_in: ScopeId,
        /// A scope where the existing registration lives.
        registered_in: ScopeId,
    },
    /// The operation targeted a closed scope.
    ScopeClosed {
        /// The closed scope that rejected the operation.
        scope: ScopeId,
    },
    /// A scope ID could not be found in the scope tree.
    ScopeNotFound {
        /// The missing scope ID.
        scope: ScopeId,
    },
    /// A plugin tried to publish a service outside its declared provides.
    ProvideNotDeclared {
        /// The plugin whose context rejected the publication.
        plugin: PluginId,
        /// The stable service name that was published.
        service: KernelName,
        /// The target provider scope that would have received the service.
        scope: ScopeId,
    },
    /// A plugin tried to resolve a service outside its declared injections.
    UndeclaredService {
        /// The plugin whose context rejected the resolution.
        plugin: PluginId,
        /// The stable service name that was requested.
        service: KernelName,
        /// The scope bound to the plugin context.
        scope: ScopeId,
    },
    /// A required service was unavailable when the plugin tried to mount.
    DependencyUnavailable {
        /// The plugin whose requirement could not be satisfied.
        plugin: PluginId,
        /// The stable name of the missing required service.
        service: KernelName,
        /// The scope in which the requirement was checked.
        scope: ScopeId,
    },
    /// The prospective dependency graph would contain a strong cycle.
    ///
    /// The path starts and ends with the candidate plugin and lists every
    /// `plugin requires service` step between them, so a caller can read the
    /// cycle rather than only knowing that one exists.
    DependencyCycle {
        /// The candidate plugin whose declarations were rejected.
        plugin: PluginId,
        /// The dependency steps forming the cycle, in traversal order.
        path: Vec<DependencyStep>,
    },
    /// A plugin declares itself as the provider of a service it requires.
    SelfDependency {
        /// The plugin that both provides and requires the service.
        plugin: PluginId,
        /// The stable name of the service.
        service: KernelName,
    },
    /// A pending operation was cancelled before it could publish.
    OperationCancelled {
        /// The plugin whose operation was cancelled.
        plugin: PluginId,
        /// The cancelled operation.
        operation: OperationId,
    },
    /// A reload or restart is already in flight for this plugin.
    ReloadAlreadyPending {
        /// The plugin that already has a pending operation.
        plugin: PluginId,
        /// The operation that is already pending.
        operation: OperationId,
    },
    /// A handler was registered with a shape that does not match the dispatch
    /// mode fixed by its event key.
    EventModeMismatch {
        /// The stable event name.
        event: KernelName,
        /// The mode declared by the key.
        expected: DispatchMode,
        /// The mode of the registration that was attempted.
        actual: DispatchMode,
    },
    /// An event handler failed and the failure stopped the dispatch.
    EventHandlerFailed {
        /// The stable event name.
        event: KernelName,
        /// The subscription sequence of the failing handler.
        subscription: u64,
        /// The handler failure.
        source: Box<KernelError>,
    },
    /// A nested event exceeded the reentrancy policy of its key.
    EventReentrancyLimit {
        /// The stable event name that was rejected.
        event: KernelName,
        /// The event names already on the dispatch path.
        path: Vec<KernelName>,
        /// The depth the rejected dispatch would have had.
        depth: u32,
    },
    /// An event dispatch stopped because its cancellation was signalled.
    EventDispatchCancelled {
        /// The stable event name.
        event: KernelName,
        /// The number of handlers that completed before the dispatch stopped.
        invoked: usize,
    },
    /// A context from a retired generation attempted to publish or subscribe.
    StaleGeneration {
        /// The plugin whose context is stale.
        plugin: PluginId,
        /// The activation owner of the stale context.
        owner: OwnerId,
        /// The generation of the stale context.
        generation: Generation,
    },
    /// A plugin with this identity is already mounted or is currently loading.
    DuplicatePlugin {
        /// The plugin identity that is already present.
        plugin: PluginId,
    },
    /// A plugin load failed after the activation transaction had started.
    PluginLoadFailed {
        /// The plugin whose load failed.
        plugin: PluginId,
        /// The generation that failed to become active.
        generation: Generation,
        /// The original load or publication failure.
        source: Box<KernelError>,
        /// Cleanup failures collected while rolling back the activation. They
        /// do not replace the original failure.
        cleanup: Vec<KernelError>,
    },
    /// A plugin lifecycle operation was not legal from the current state.
    InvalidStateTransition {
        /// The plugin whose state rejected the operation.
        plugin: PluginId,
        /// The state observed before the operation.
        from: PluginState,
        /// The state the operation tried to enter.
        to: PluginState,
    },
    /// Plugin code panicked while the kernel called it.
    ///
    /// The panic payload is deliberately absent: it can contain caller data
    /// that must not appear in a log or an adapter response.
    PluginPanicked {
        /// The plugin whose code panicked.
        plugin: PluginId,
        /// The generation the plugin was loading, stopping or being created for.
        generation: Generation,
        /// The lifecycle stage that panicked.
        stage: PanicStage,
    },
    /// An event handler panicked during dispatch.
    ///
    /// The panic payload is deliberately absent, as for
    /// [`KernelError::PluginPanicked`].
    EventHandlerPanicked {
        /// The stable event name.
        event: KernelName,
        /// The subscription sequence of the panicking handler.
        subscription: u64,
    },
    /// An effect drain finished with one or more cleanup failures.
    EffectDrainFailed {
        /// The plugin that owned the effect group.
        plugin: PluginId,
        /// The activation that owned the effect group.
        owner: OwnerId,
        /// The generation that owned the effect group.
        generation: Generation,
        /// Every cleanup failure, in drain order. Cleanup continued after a
        /// failure, so this list may contain more than one entry.
        failures: Vec<KernelError>,
    },
    /// A cancellable drain stopped before every cleanup ran.
    ///
    /// The group is already revoked and its pending effects are owned by the
    /// kernel or caller until a later drain finishes them. `active_leases`
    /// reports how many leases still protected the group when the attempt
    /// stopped.
    DrainCancelled {
        /// The plugin that owned the effect group.
        plugin: PluginId,
        /// The activation that owned the effect group.
        owner: OwnerId,
        /// The generation that owned the effect group.
        generation: Generation,
        /// The number of leases still active when the attempt stopped.
        active_leases: usize,
    },
    /// A drain was skipped because another caller was already draining the
    /// same effect group.
    DrainSkipped {
        /// The plugin that owned the effect group.
        plugin: PluginId,
        /// The activation that owned the effect group.
        owner: OwnerId,
        /// The generation that owned the effect group.
        generation: Generation,
    },
    /// An adapter outside the kernel reported the failure.
    ///
    /// The kernel carries the adapter's own identity, stable code and message
    /// rather than reclassifying the failure as a kernel invariant bug. The
    /// structured fields keep the real cause readable after the error is
    /// wrapped, for example as
    /// [`PluginLoadFailed`](KernelError::PluginLoadFailed)`::source` or as a
    /// collected notify failure.
    AdapterFailed {
        /// The stable adapter name that reported the failure, such as
        /// `"lua-host"`. It is the adapter's contract spelling, not a plugin
        /// or service name.
        adapter: &'static str,
        /// The adapter's own stable error code, in the adapter's uppercase
        /// spelling, such as `"PACKAGE_INVALID"`.
        code: &'static str,
        /// The adapter's human-readable failure message, such as the Lua
        /// compiler's syntax error text.
        message: String,
    },
    /// An internal invariant failed.
    InternalState {
        /// A stable description of the failed invariant.
        detail: &'static str,
    },
}

impl KernelError {
    /// Returns the stable classification of this error.
    pub const fn code(&self) -> KernelErrorCode {
        match self {
            Self::ServiceNotFound { .. } => KernelErrorCode::ServiceNotFound,
            Self::ServiceTypeMismatch { .. } => KernelErrorCode::ServiceTypeMismatch,
            Self::ServiceOutsideScope { .. } => KernelErrorCode::ServiceOutsideScope,
            Self::DuplicateService { .. } => KernelErrorCode::DuplicateService,
            Self::ScopeClosed { .. } => KernelErrorCode::ScopeClosed,
            Self::ScopeNotFound { .. } => KernelErrorCode::ScopeNotFound,
            Self::UndeclaredService { .. } => KernelErrorCode::UndeclaredService,
            Self::ProvideNotDeclared { .. } => KernelErrorCode::ProvideNotDeclared,
            Self::DependencyUnavailable { .. } => KernelErrorCode::DependencyUnavailable,
            Self::DependencyCycle { .. } => KernelErrorCode::DependencyCycle,
            Self::SelfDependency { .. } => KernelErrorCode::SelfDependency,
            Self::OperationCancelled { .. } => KernelErrorCode::OperationCancelled,
            Self::ReloadAlreadyPending { .. } => KernelErrorCode::ReloadAlreadyPending,
            Self::EventModeMismatch { .. } => KernelErrorCode::EventModeMismatch,
            Self::EventHandlerFailed { .. } => KernelErrorCode::EventHandlerFailed,
            Self::EventReentrancyLimit { .. } => KernelErrorCode::EventReentrancyLimit,
            Self::EventDispatchCancelled { .. } => KernelErrorCode::EventDispatchCancelled,
            Self::StaleGeneration { .. } => KernelErrorCode::StaleGeneration,
            Self::DuplicatePlugin { .. } => KernelErrorCode::DuplicatePlugin,
            Self::PluginLoadFailed { .. } => KernelErrorCode::PluginLoadFailed,
            Self::InvalidStateTransition { .. } => KernelErrorCode::InvalidStateTransition,
            Self::EffectDrainFailed { .. } => KernelErrorCode::EffectDrainFailed,
            Self::PluginPanicked { .. } => KernelErrorCode::PluginPanicked,
            Self::EventHandlerPanicked { .. } => KernelErrorCode::EventHandlerPanicked,
            Self::DrainCancelled { .. } => KernelErrorCode::DrainCancelled,
            Self::DrainSkipped { .. } => KernelErrorCode::DrainSkipped,
            Self::AdapterFailed { .. } => KernelErrorCode::AdapterFailed,
            Self::InternalState { .. } => KernelErrorCode::InternalStateError,
        }
    }

    pub(crate) fn service_not_found(service: impl Into<KernelName>, scope: ScopeId) -> Self {
        Self::ServiceNotFound {
            service: service.into(),
            scope,
        }
    }

    pub(crate) fn service_type_mismatch(
        service: impl Into<KernelName>,
        expected: &'static str,
        actual: &'static str,
        scope: ScopeId,
    ) -> Self {
        Self::ServiceTypeMismatch {
            service: service.into(),
            expected,
            actual,
            scope,
        }
    }

    pub(crate) fn service_outside_scope(
        service: impl Into<KernelName>,
        requested_in: ScopeId,
        registered_in: ScopeId,
    ) -> Self {
        Self::ServiceOutsideScope {
            service: service.into(),
            requested_in,
            registered_in,
        }
    }

    pub(crate) fn duplicate_service(
        service: impl Into<KernelName>,
        requested_in: ScopeId,
        registered_in: ScopeId,
    ) -> Self {
        Self::DuplicateService {
            service: service.into(),
            requested_in,
            registered_in,
        }
    }

    pub(crate) const fn scope_closed(scope: ScopeId) -> Self {
        Self::ScopeClosed { scope }
    }

    pub(crate) const fn scope_not_found(scope: ScopeId) -> Self {
        Self::ScopeNotFound { scope }
    }

    pub(crate) fn provide_not_declared(
        plugin: PluginId,
        service: impl Into<KernelName>,
        scope: ScopeId,
    ) -> Self {
        Self::ProvideNotDeclared {
            plugin,
            service: service.into(),
            scope,
        }
    }

    pub(crate) fn undeclared_service(
        plugin: PluginId,
        service: impl Into<KernelName>,
        scope: ScopeId,
    ) -> Self {
        Self::UndeclaredService {
            plugin,
            service: service.into(),
            scope,
        }
    }

    pub(crate) const fn duplicate_plugin(plugin: PluginId) -> Self {
        Self::DuplicatePlugin { plugin }
    }

    pub(crate) fn dependency_cycle(plugin: PluginId, path: Vec<DependencyStep>) -> Self {
        Self::DependencyCycle { plugin, path }
    }

    pub(crate) fn self_dependency(plugin: PluginId, service: impl Into<KernelName>) -> Self {
        Self::SelfDependency {
            plugin,
            service: service.into(),
        }
    }

    pub(crate) const fn operation_cancelled(plugin: PluginId, operation: OperationId) -> Self {
        Self::OperationCancelled { plugin, operation }
    }

    pub(crate) const fn reload_already_pending(plugin: PluginId, operation: OperationId) -> Self {
        Self::ReloadAlreadyPending { plugin, operation }
    }

    pub(crate) fn event_mode_mismatch(
        event: impl Into<KernelName>,
        expected: DispatchMode,
        actual: DispatchMode,
    ) -> Self {
        Self::EventModeMismatch {
            event: event.into(),
            expected,
            actual,
        }
    }

    pub(crate) fn event_handler_failed(
        event: impl Into<KernelName>,
        subscription: u64,
        source: KernelError,
    ) -> Self {
        Self::EventHandlerFailed {
            event: event.into(),
            subscription,
            source: Box::new(source),
        }
    }

    pub(crate) fn event_reentrancy_limit(
        event: impl Into<KernelName>,
        path: Vec<KernelName>,
        depth: u32,
    ) -> Self {
        Self::EventReentrancyLimit {
            event: event.into(),
            path,
            depth,
        }
    }

    pub(crate) fn event_dispatch_cancelled(event: impl Into<KernelName>, invoked: usize) -> Self {
        Self::EventDispatchCancelled {
            event: event.into(),
            invoked,
        }
    }

    pub(crate) const fn stale_generation(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
    ) -> Self {
        Self::StaleGeneration {
            plugin,
            owner,
            generation,
        }
    }

    pub(crate) fn plugin_load_failed(
        plugin: PluginId,
        generation: Generation,
        source: KernelError,
        cleanup: Vec<KernelError>,
    ) -> Self {
        Self::PluginLoadFailed {
            plugin,
            generation,
            source: Box::new(source),
            cleanup,
        }
    }

    pub(crate) const fn invalid_state_transition(
        plugin: PluginId,
        from: PluginState,
        to: PluginState,
    ) -> Self {
        Self::InvalidStateTransition { plugin, from, to }
    }

    pub(crate) fn plugin_panicked(
        plugin: PluginId,
        generation: Generation,
        stage: PanicStage,
    ) -> Self {
        Self::PluginPanicked {
            plugin,
            generation,
            stage,
        }
    }

    pub(crate) fn event_handler_panicked(event: impl Into<KernelName>, subscription: u64) -> Self {
        Self::EventHandlerPanicked {
            event: event.into(),
            subscription,
        }
    }

    pub(crate) fn effect_drain_failed(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
        failures: Vec<KernelError>,
    ) -> Self {
        Self::EffectDrainFailed {
            plugin,
            owner,
            generation,
            failures,
        }
    }

    pub(crate) const fn drain_cancelled(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
        active_leases: usize,
    ) -> Self {
        Self::DrainCancelled {
            plugin,
            owner,
            generation,
            active_leases,
        }
    }

    pub(crate) const fn drain_skipped(
        plugin: PluginId,
        owner: OwnerId,
        generation: Generation,
    ) -> Self {
        Self::DrainSkipped {
            plugin,
            owner,
            generation,
        }
    }

    pub(crate) const fn internal_state(detail: &'static str) -> Self {
        Self::InternalState { detail }
    }

    /// Creates an [`KernelError::AdapterFailed`] for a failure an adapter
    /// reported through the kernel boundary.
    ///
    /// Use it to keep an external stable code and message instead of
    /// collapsing the failure into [`KernelError::InternalState`]. The adapter
    /// name and code are contract spellings, so pass a literal rather than a
    /// value formatted for a single message.
    ///
    /// # Examples
    ///
    /// ```
    /// use freya_kernel::{KernelError, KernelErrorCode};
    ///
    /// let error = KernelError::adapter_failed("lua-host", "PACKAGE_INVALID", "unexpected symbol");
    /// assert_eq!(error.code(), KernelErrorCode::AdapterFailed);
    /// ```
    pub fn adapter_failed(
        adapter: &'static str,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self::AdapterFailed {
            adapter,
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for KernelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] ", self.code())?;
        match self {
            Self::ServiceNotFound { service, scope } => {
                write!(
                    formatter,
                    "service `{service}` is not registered or visible from {scope}"
                )
            }
            Self::ServiceTypeMismatch {
                service,
                expected,
                actual,
                scope,
            } => write!(
                formatter,
                "service `{service}` in {scope} has type mismatch: expected `{expected}`, found `{actual}`"
            ),
            Self::ServiceOutsideScope {
                service,
                requested_in,
                registered_in,
            } => write!(
                formatter,
                "service `{service}` requested from {requested_in} is registered in {registered_in}, outside the requesting scope"
            ),
            Self::DuplicateService {
                service,
                requested_in,
                registered_in,
            } => write!(
                formatter,
                "service `{service}` is already registered in {registered_in} and visible from {requested_in}"
            ),
            Self::ScopeClosed { scope } => write!(formatter, "scope {scope} is closed"),
            Self::ScopeNotFound { scope } => write!(formatter, "scope {scope} was not found"),
            Self::ProvideNotDeclared {
                plugin,
                service,
                scope,
            } => write!(
                formatter,
                "{plugin} did not declare service `{service}` for publication in {scope}"
            ),
            Self::UndeclaredService {
                plugin,
                service,
                scope,
            } => write!(
                formatter,
                "{plugin} did not declare service `{service}` for resolution in {scope}"
            ),
            Self::DependencyUnavailable {
                plugin,
                service,
                scope,
            } => write!(
                formatter,
                "required service `{service}` for {plugin} is unavailable in {scope}"
            ),
            Self::DependencyCycle { plugin, path } => {
                write!(formatter, "{plugin} would join a dependency cycle: ")?;
                for (index, step) in path.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(" -> ")?;
                    }
                    write!(formatter, "{}({})", step.plugin(), step.service())?;
                }
                Ok(())
            }
            Self::SelfDependency { plugin, service } => write!(
                formatter,
                "{plugin} requires service `{service}` that it also provides"
            ),
            Self::OperationCancelled { plugin, operation } => {
                write!(formatter, "{operation} for {plugin} was cancelled")
            }
            Self::ReloadAlreadyPending { plugin, operation } => {
                write!(formatter, "{plugin} already has pending {operation}")
            }
            Self::EventModeMismatch {
                event,
                expected,
                actual,
            } => write!(
                formatter,
                "event `{event}` is declared as {} but the handler was registered as {}",
                expected.as_str(),
                actual.as_str()
            ),
            Self::EventHandlerFailed {
                event,
                subscription,
                source,
            } => write!(
                formatter,
                "handler {subscription} for event `{event}` failed with `{source}`"
            ),
            Self::EventReentrancyLimit {
                event,
                path,
                depth,
            } => write!(
                formatter,
                "event `{event}` was rejected at depth {depth} with path {path:?}"
            ),
            Self::EventDispatchCancelled { event, invoked } => write!(
                formatter,
                "dispatch of event `{event}` was cancelled after {invoked} handler(s)"
            ),
            Self::StaleGeneration {
                plugin,
                owner,
                generation,
            } => write!(
                formatter,
                "{plugin} activation {owner} at {generation} is no longer current"
            ),
            Self::DuplicatePlugin { plugin } => write!(formatter, "{plugin} is already present"),
            Self::PluginLoadFailed {
                plugin,
                generation,
                source,
                cleanup,
            } => write!(
                formatter,
                "{plugin} failed to load at {generation} with `{source}` and {} cleanup failure(s)",
                cleanup.len()
            ),
            Self::InvalidStateTransition { plugin, from, to } => write!(
                formatter,
                "{plugin} cannot transition from {} to {}",
                from.as_str(),
                to.as_str()
            ),
            Self::EffectDrainFailed {
                plugin,
                owner,
                generation,
                failures,
            } => write!(
                formatter,
                "{plugin} activation {owner} at {generation} failed to drain {} cleanup effect(s)",
                failures.len()
            ),
            Self::PluginPanicked {
                plugin,
                generation,
                stage,
            } => write!(
                formatter,
                "{plugin} panicked during {} at {generation}",
                stage.as_str()
            ),
            Self::EventHandlerPanicked {
                event,
                subscription,
            } => write!(
                formatter,
                "handler {subscription} for event `{event}` panicked"
            ),
            Self::DrainCancelled {
                plugin,
                owner,
                generation,
                active_leases,
            } => write!(
                formatter,
                "drain for {plugin} activation {owner} at {generation} was cancelled with {active_leases} active lease(s)"
            ),
            Self::DrainSkipped {
                plugin,
                owner,
                generation,
            } => write!(
                formatter,
                "drain for {plugin} activation {owner} at {generation} was already owned by another driver"
            ),
            Self::AdapterFailed {
                adapter,
                code,
                message,
            } => write!(
                formatter,
                "the `{adapter}` adapter failed with `[{code}]`: {message}"
            ),
            Self::InternalState { detail } => {
                write!(formatter, "internal kernel state error: {detail}")
            }
        }
    }
}

impl Error for KernelError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PluginLoadFailed { source, .. } => Some(source.as_ref()),
            Self::EventHandlerFailed { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_adapter_failure_keeps_the_adapter_code_and_message() {
        let error = KernelError::adapter_failed(
            "lua-host",
            "PACKAGE_INVALID",
            "unexpected symbol near '<eof>'",
        );
        assert_eq!(error.code(), KernelErrorCode::AdapterFailed);
        assert_eq!(error.code().as_str(), "ADAPTER_FAILED");
        match &error {
            KernelError::AdapterFailed {
                adapter,
                code,
                message,
            } => {
                assert_eq!(*adapter, "lua-host");
                assert_eq!(*code, "PACKAGE_INVALID");
                assert_eq!(message, "unexpected symbol near '<eof>'");
            }
            other => panic!("expected an adapter failure, got {other}"),
        }
        let display = error.to_string();
        assert!(display.contains("ADAPTER_FAILED"), "{display}");
        assert!(display.contains("lua-host"), "{display}");
        assert!(display.contains("PACKAGE_INVALID"), "{display}");
        assert!(
            display.contains("unexpected symbol near '<eof>'"),
            "{display}"
        );
    }

    #[test]
    fn an_adapter_failure_is_not_an_internal_state_error() {
        let error = KernelError::adapter_failed("lua-host", "IO", "reading `pkg.lua` failed");
        assert_ne!(error.code(), KernelErrorCode::InternalStateError);
        assert!(!error.to_string().contains("internal kernel state"));
        assert!(error.source().is_none());
    }

    #[test]
    fn adapter_failures_compare_and_clone_by_their_fields() {
        let error = KernelError::adapter_failed("lua-host", "IO", "missing file");
        assert_eq!(error.clone(), error);
        assert_ne!(
            error,
            KernelError::adapter_failed("lua-host", "IO", "another file")
        );
    }
}
