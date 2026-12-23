//! Replaceable sandbox execution enforcer seam.

use super::enforcement::SandboxEnforcement;
use super::error::SandboxError;
use super::output::SandboxOutput;
use super::plan::SandboxPlan;

/// Replaceable sandbox execution backend seam.
///
/// The backend receives a fully authorized, validated and bounded
/// [`SandboxPlan`] and must enforce every confinement, limit, deadline,
/// cancellation and enforcement rule in it. A backend that starts a process
/// must terminate and reap its direct child on deadline or cancellation and
/// return before it leaves unscoped work behind.
///
/// [`SandboxEnforcer::enforced_enforcement`] defaults to
/// [`SandboxEnforcement::HostPolicyOnly`], so an implementation that does not
/// explicitly override it never claims OS isolation. Only a host-supplied
/// backend that structurally installs OS-level filesystem, network, process
/// and resource confinement may report [`SandboxEnforcement::OsIsolation`];
/// this crate ships no OS-specific backend and no unconfined fallback.
pub trait SandboxEnforcer: Send + Sync {
    /// Returns the confinement boundary this backend structurally guarantees.
    ///
    /// The default is [`SandboxEnforcement::HostPolicyOnly`] so an omission
    /// fails closed instead of overclaiming OS isolation.
    fn enforced_enforcement(&self) -> SandboxEnforcement {
        SandboxEnforcement::HostPolicyOnly
    }

    /// Executes one validated sandbox plan.
    ///
    /// # Errors
    ///
    /// Returns stable structured [`SandboxError`] failures for execution,
    /// timeout, cancellation, output quota or backend failures. The adapter
    /// propagates these failures unchanged and keeps their stable codes.
    fn execute(&self, plan: &SandboxPlan) -> Result<SandboxOutput, SandboxError>;
}
