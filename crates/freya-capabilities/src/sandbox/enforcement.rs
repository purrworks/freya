//! Sandbox enforcement boundary vocabulary.

use std::fmt;

/// The confinement boundary a sandbox request requires or a backend
/// structurally guarantees.
///
/// The variants are ordered from weakest to strongest. [`Self::HostPolicyOnly`]
/// is the host-policy confinement boundary only: policy allowlists, path and
/// host matching, argument validation, output quotas, deadlines, cancellation
/// and direct-child reaping, without OS-level isolation. [`Self::OsIsolation`]
/// requires OS-level filesystem, network, process and resource confinement in
/// addition to the host-policy checks. A backend that cannot structurally
/// enforce OS isolation must never report it, and the adapter rejects a
/// request requiring a stronger boundary than the backend guarantees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SandboxEnforcement {
    /// Host-policy confinement only; no OS process, filesystem, network or
    /// resource isolation is guaranteed.
    HostPolicyOnly,
    /// Host-policy confinement plus OS-level isolation.
    OsIsolation,
}

impl SandboxEnforcement {
    /// Returns the stable lowercase spelling used in diagnostics and policy.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostPolicyOnly => "host_policy_only",
            Self::OsIsolation => "os_isolation",
        }
    }

    /// Returns whether this boundary is at least as strong as `required`.
    ///
    /// [`Self::OsIsolation`] satisfies both levels because it includes the
    /// host-policy checks; [`Self::HostPolicyOnly`] never satisfies
    /// [`Self::OsIsolation`].
    pub const fn guarantees(self, required: Self) -> bool {
        match (self, required) {
            (Self::OsIsolation, _) => true,
            (Self::HostPolicyOnly, Self::HostPolicyOnly) => true,
            (Self::HostPolicyOnly, Self::OsIsolation) => false,
        }
    }

    /// Returns whether this boundary requires OS-level isolation.
    pub const fn requires_os_isolation(self) -> bool {
        matches!(self, Self::OsIsolation)
    }
}

impl fmt::Display for SandboxEnforcement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
