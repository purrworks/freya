//! Replaceable backend boundary for host-issued network authority.
//!
//! [`NetworkBackend`] is the network capability port. A backend issues
//! non-forgeable [`NetworkAccess`] tokens only from host-controlled
//! authorization, enforces the exact host allowlist, request/response bounds,
//! deadlines and cancellation, and returns structured [`NetworkError`]
//! failures. It never executes Lua, calls a model provider, consults a frontend
//! or holds a lock across an await.

use async_trait::async_trait;
use freya_kernel::Cancellation;

use super::access::NetworkAccess;
use super::error::NetworkError;
use super::host::NetworkHost;
use super::request::{NetworkRequest, NetworkResponse};

/// Replaceable host-issued network capability backend.
///
/// Capability policy belongs to the host: the runtime declares and approves
/// `capability/v1` network grants in the Host Capability Broker and only then
/// calls [`NetworkBackend::issue_access`] with the exact resolved app package
/// identity, app instance identity and exact requested host. A grant for one
/// host never widens to another host, subdomain or subject, and stopping an app
/// instance permanently revokes every access for that instance.
#[async_trait]
pub trait NetworkBackend: Send + Sync {
    /// Issues a host-issued, non-forgeable access for one exact subject and
    /// approved host allowlist.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// a host approves the matching `capability/v1` network grants for the
    /// resolved app package, app instance and exact hosts. Issuance fails
    /// closed for an invalid identity, an empty host allowlist, or a stopped
    /// instance identity.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidIdentity`](super::NetworkErrorCode::InvalidIdentity)
    /// for an invalid app or instance identity,
    /// [`NetworkErrorCode::InvalidRequest`](super::NetworkErrorCode::InvalidRequest)
    /// for an empty host allowlist,
    /// [`NetworkErrorCode::Revoked`](super::NetworkErrorCode::Revoked) for a
    /// stopped instance identity and
    /// [`NetworkErrorCode::Unavailable`](super::NetworkErrorCode::Unavailable)
    /// when an authority identity cannot be allocated.
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_hosts: &[NetworkHost],
    ) -> Result<NetworkAccess, NetworkError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token; a new host
    /// issuance for the same still-live instance is a distinct access.
    fn revoke_access(&self, access: &NetworkAccess) -> bool;

    /// Stops one app instance: permanently revokes every access issued for
    /// that app and instance.
    ///
    /// Returns the number of active accesses newly revoked; repeated stops are
    /// idempotent. The stopped identity cannot receive a new access.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidIdentity`](super::NetworkErrorCode::InvalidIdentity)
    /// for invalid identities.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, NetworkError>;

    /// Sends one request through the configured transport after enforcing
    /// authority, exact host allowlist, payload bounds, deadline and
    /// cancellation rules.
    ///
    /// The adapter checks cancellation before the transport runs, enforces the
    /// deadline with the transport or a configured timer, revalidates the
    /// access after the transport completes so a concurrent revocation is
    /// reported fail-closed, and rejects an oversized response. With no
    /// configured transport an authorized request fails with
    /// [`NetworkErrorCode::TransportUnavailable`](super::NetworkErrorCode::TransportUnavailable).
    ///
    /// # Errors
    ///
    /// Returns access and host denial codes before any transport call, request
    /// bound, timeout-unenforced, cancellation, transport, timeout and response
    /// bound failures with stable [`NetworkErrorCode`](super::NetworkErrorCode)
    /// values.
    async fn send(
        &self,
        access: &NetworkAccess,
        request: NetworkRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<NetworkResponse, NetworkError>;
}
