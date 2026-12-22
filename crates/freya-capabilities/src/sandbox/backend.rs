//! Replaceable capability port for host-issued sandbox authority.

use freya_kernel::Cancellation;

use super::access::SandboxAccess;
use super::enforcement::SandboxEnforcement;
use super::error::SandboxError;
use super::output::SandboxOutput;
use super::request::SandboxRequest;
use super::scope::SandboxScope;

/// Replaceable host-issued sandbox capability backend.
///
/// Capability policy belongs to the host: host composition declares and
/// approves the matching `capability/v1` grants in the Host Capability Broker
/// and only then calls [`SandboxBackend::issue_access`] with the exact resolved
/// app package identity, app instance identity and host-approved resource
/// scope. A sandbox grant never widens across apps, instances, programs,
/// filesystem scopes or network hosts, and stopping an app instance
/// permanently revokes every access for that instance.
pub trait SandboxBackend: Send + Sync {
    /// Returns the confinement boundary this backend can guarantee, or `None`
    /// when no execution enforcer is configured and every execution fails
    /// closed.
    fn enforced_enforcement(&self) -> Option<SandboxEnforcement>;

    /// Issues a host-issued, non-forgeable access for one exact subject and
    /// resource scope.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// the host approves the matching `capability/v1` storage, network and
    /// process grants for the resolved app package, app instance and exact
    /// resources. Every program, read/write scope and exact network host must
    /// be present in the host-configured sandbox policy.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidIdentity`](super::SandboxErrorCode::InvalidIdentity)
    /// for an invalid app or instance identity,
    /// [`SandboxErrorCode::ProgramDenied`](super::SandboxErrorCode::ProgramDenied)
    /// for a program outside the policy allowlist,
    /// [`SandboxErrorCode::PathDenied`](super::SandboxErrorCode::PathDenied)
    /// for a filesystem scope outside the policy allowlist,
    /// [`SandboxErrorCode::HostDenied`](super::SandboxErrorCode::HostDenied)
    /// for a network host outside the policy allowlist,
    /// [`SandboxErrorCode::Revoked`](super::SandboxErrorCode::Revoked) for a
    /// stopped instance identity and
    /// [`SandboxErrorCode::Unavailable`](super::SandboxErrorCode::Unavailable)
    /// when an authority identity cannot be allocated.
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: &SandboxScope,
    ) -> Result<SandboxAccess, SandboxError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token; a new host
    /// issuance for the same still-live instance is a distinct access.
    fn revoke_access(&self, access: &SandboxAccess) -> bool;

    /// Stops one app instance: permanently revokes every access issued for
    /// that app and instance.
    ///
    /// Returns the number of active accesses newly revoked; repeated stops are
    /// idempotent. The stopped identity cannot receive a new access.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidIdentity`](super::SandboxErrorCode::InvalidIdentity)
    /// for invalid identities.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SandboxError>;

    /// Validates authority, request scope, bounds, deadline, enforcement and
    /// cancellation, then executes one bounded sandbox operation through the
    /// configured enforcer.
    ///
    /// The adapter rejects a request whose exact resources are not approved by
    /// the access, whose arguments or timeout violate the limits, or whose
    /// required enforcement boundary is unavailable or stronger than the
    /// configured enforcer guarantees before the enforcer is called; it never
    /// silently downgrades an OS-isolation request to host policy or runs
    /// unconfined. Cancellation is observed before and after the enforcer
    /// call, and revocation observed after the enforcer completes is reported
    /// fail-closed.
    ///
    /// # Errors
    ///
    /// Returns stable structured [`SandboxError`] failures for authority,
    /// resource, argument, enforcement, cancellation and output quota rules
    /// plus the enforcer's own structured failures unchanged.
    fn execute(
        &self,
        access: &SandboxAccess,
        request: SandboxRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<SandboxOutput, SandboxError>;
}
