//! Stable kernel error codes and the structured error returned by service and
//! scope operations.

use std::error::Error;
use std::fmt;

use crate::id::ScopeId;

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
            Self::InternalStateError => "INTERNAL_STATE_ERROR",
        }
    }
}

impl fmt::Display for KernelErrorCode {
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
        service: &'static str,
        /// The scope from which the service was requested.
        scope: ScopeId,
    },
    /// The visible service's Rust type differs from the requested key's type.
    ServiceTypeMismatch {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: &'static str,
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
        service: &'static str,
        /// The scope from which the service was requested.
        requested_in: ScopeId,
        /// A scope where the service is registered.
        registered_in: ScopeId,
    },
    /// The service name is already visible to the scope.
    DuplicateService {
        /// The stable service name from the [`ServiceKey`](crate::ServiceKey).
        service: &'static str,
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
            Self::InternalState { .. } => KernelErrorCode::InternalStateError,
        }
    }

    pub(crate) const fn service_not_found(service: &'static str, scope: ScopeId) -> Self {
        Self::ServiceNotFound { service, scope }
    }

    pub(crate) const fn service_type_mismatch(
        service: &'static str,
        expected: &'static str,
        actual: &'static str,
        scope: ScopeId,
    ) -> Self {
        Self::ServiceTypeMismatch {
            service,
            expected,
            actual,
            scope,
        }
    }

    pub(crate) const fn service_outside_scope(
        service: &'static str,
        requested_in: ScopeId,
        registered_in: ScopeId,
    ) -> Self {
        Self::ServiceOutsideScope {
            service,
            requested_in,
            registered_in,
        }
    }

    pub(crate) const fn duplicate_service(
        service: &'static str,
        requested_in: ScopeId,
        registered_in: ScopeId,
    ) -> Self {
        Self::DuplicateService {
            service,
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

    pub(crate) const fn internal_state(detail: &'static str) -> Self {
        Self::InternalState { detail }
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
            Self::InternalState { detail } => {
                write!(formatter, "internal kernel state error: {detail}")
            }
        }
    }
}

impl Error for KernelError {}
