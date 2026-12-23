//! Replaceable backend boundary for host-issued process authority.
//!
//! [`ProcessBackend`] is the process capability port. A backend issues
//! non-forgeable [`ProcessAccess`] tokens only from host-controlled
//! authorization, enforces the host-configured executable allowlist,
//! argument, environment, quota and deadline policy, and returns structured
//! [`ProcessError`] failures. It never executes Lua, calls a model provider or
//! consults a frontend.

use freya_kernel::Cancellation;

use super::access::ProcessAccess;
use super::error::ProcessError;
use super::request::{ProcessOutput, ProcessRequest};

/// Replaceable host-issued process capability backend.
///
/// Capability policy belongs to the host: the runtime declares and approves
/// `capability/v1` process grants in the Host Capability Broker and only then
/// calls [`ProcessBackend::issue_access`] with the exact resolved app package
/// identity, app instance identity and exact requested program key within the
/// host-configured executable allowlist. A process grant never widens to
/// another app, instance or executable, and stopping an app instance
/// permanently revokes every access for that instance.
pub trait ProcessBackend: Send + Sync {
    /// Issues a host-issued, non-forgeable access for one exact subject and
    /// approved program-key set.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// a host approves the matching `capability/v1` process grant for the
    /// resolved app package, app instance and approved programs. Every program
    /// key must be present in the host-configured executable allowlist.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidIdentity`](super::ProcessErrorCode::InvalidIdentity)
    /// for an invalid app or instance identity,
    /// [`ProcessErrorCode::InvalidRequest`](super::ProcessErrorCode::InvalidRequest)
    /// for an empty program set,
    /// [`ProcessErrorCode::ExecutableDenied`](super::ProcessErrorCode::ExecutableDenied)
    /// for a program key outside the executable allowlist,
    /// [`ProcessErrorCode::Revoked`](super::ProcessErrorCode::Revoked) for a
    /// stopped instance identity and
    /// [`ProcessErrorCode::Unavailable`](super::ProcessErrorCode::Unavailable)
    /// when an authority identity cannot be allocated.
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_programs: &[&str],
    ) -> Result<ProcessAccess, ProcessError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token; a new host
    /// issuance for the same still-live instance is a distinct access.
    fn revoke_access(&self, access: &ProcessAccess) -> bool;

    /// Stops one app instance: permanently revokes every access issued for
    /// that app and instance.
    ///
    /// Returns the number of active accesses newly revoked; repeated stops are
    /// idempotent. The stopped identity cannot receive a new access.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidIdentity`](super::ProcessErrorCode::InvalidIdentity)
    /// for invalid identities.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, ProcessError>;

    /// Validates authority, sandbox requirement, executable allowlist,
    /// arguments and bounds, then runs one bounded child process.
    ///
    /// The adapter rejects a request that requires
    /// [`ProcessSandbox::OsIsolation`](super::ProcessSandbox::OsIsolation)
    /// with
    /// [`ProcessErrorCode::SandboxUnavailable`](super::ProcessErrorCode::SandboxUnavailable)
    /// before the runner is called; it never silently downgrades an OS sandbox
    /// request to the host-policy boundary. Cancellation is observed before
    /// and after the runner call, and revocation observed after the runner
    /// completes is reported fail-closed.
    ///
    /// # Errors
    ///
    /// Returns stable structured [`ProcessError`] failures for authority,
    /// allowlist, request, argument, sandbox, cancellation and output quota
    /// rules plus the runner's spawn, I/O, timeout and cancellation failures.
    fn run(
        &self,
        access: &ProcessAccess,
        request: ProcessRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<ProcessOutput, ProcessError>;
}
