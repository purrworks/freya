//! Replaceable backend boundary for host-issued local skill catalog authority.
//!
//! [`SkillBackend`] is the skill catalog capability port. A backend issues
//! non-forgeable [`SkillAccess`] tokens only from host-controlled policy,
//! enforces exact root approval, bounded reads and search, observes host
//! cancellation and returns structured [`SkillError`] failures. It never
//! executes Lua, runs scripts, calls a model provider, consults a frontend or
//! exposes a host path.

use freya_kernel::Cancellation;

use super::access::SkillAccess;
use super::entry::{SkillEntry, SkillQuery};
use super::error::SkillError;

/// Replaceable host-issued local skill catalog backend.
///
/// Capability policy belongs to the host: a future runtime wiring approves
/// the applicable host policy/grants and only then calls
/// [`SkillBackend::issue_access`] with the exact resolved app package
/// identity, app instance identity and approved root ids. No Lua binding or
/// script-reachable token, root id, host path or catalog path is defined here.
/// Stopping an app instance permanently revokes every access for that instance.
pub trait SkillBackend: Send + Sync {
    /// Issues a host-issued, non-forgeable access for one exact subject and
    /// approved root id set.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// host policy/grants approve the roots for the resolved app package and
    /// app instance. Issuance fails closed for an invalid identity, an empty
    /// or duplicate root set, an unknown root id or a stopped instance.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidIdentity`](super::SkillErrorCode::InvalidIdentity),
    /// [`SkillErrorCode::InvalidRequest`](super::SkillErrorCode::InvalidRequest),
    /// [`SkillErrorCode::RootDenied`](super::SkillErrorCode::RootDenied),
    /// [`SkillErrorCode::Revoked`](super::SkillErrorCode::Revoked) or
    /// [`SkillErrorCode::Unavailable`](super::SkillErrorCode::Unavailable).
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_roots: &[&str],
    ) -> Result<SkillAccess, SkillError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token.
    fn revoke_access(&self, access: &SkillAccess) -> bool;

    /// Stops one app instance: permanently revokes every skill access issued
    /// for that app and instance.
    ///
    /// Returns the number of active accesses newly revoked; repeated stops are
    /// idempotent. The stopped identity cannot receive a new access.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidIdentity`](super::SkillErrorCode::InvalidIdentity)
    /// for invalid identities.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SkillError>;

    /// Searches or lists the authorized skill catalog with bounded pagination.
    ///
    /// The query is validated against the adapter limits, cancellation is
    /// observed before and after the operation and the access authority is
    /// revalidated before results are returned. Entries carry no host paths.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, query, limit, cancellation or catalog
    /// failures with stable [`SkillErrorCode`](super::SkillErrorCode) values.
    fn search(
        &self,
        access: &SkillAccess,
        query: SkillQuery,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<SkillEntry>, SkillError>;

    /// Lists the authorized skill catalog in name order with bounded
    /// pagination.
    ///
    /// This is the empty query with the requested page. `limit` of `None`
    /// uses the adapter's bounded default page size; an explicit limit larger
    /// than the configured bound is rejected.
    ///
    /// # Errors
    ///
    /// The same as [`SkillBackend::search`].
    fn list(
        &self,
        access: &SkillAccess,
        limit: Option<usize>,
        offset: usize,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<SkillEntry>, SkillError> {
        let query = match limit {
            Some(limit) => SkillQuery::all().limit(limit),
            None => SkillQuery::all(),
        }
        .offset(offset);
        self.search(access, query, cancellation)
    }

    /// Reads the bounded markdown body of one authorized skill.
    ///
    /// The `SKILL.md` file is re-read through confined path checks, its
    /// frontmatter is re-parsed and its name must still match the catalog
    /// entry. The body byte limit is enforced before returning. The access
    /// authority is revalidated after the filesystem read so a concurrent
    /// revocation fails closed.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, name, confinement, parsing, limit,
    /// cancellation or filesystem failures with stable
    /// [`SkillErrorCode`](super::SkillErrorCode) values.
    fn read_body(
        &self,
        access: &SkillAccess,
        name: &str,
        cancellation: Option<&Cancellation>,
    ) -> Result<String, SkillError>;

    /// Reads one bounded resource file confined inside an authorized skill
    /// directory.
    ///
    /// The relative path is validated as a closed confined path; absolute
    /// paths, drive prefixes, traversal and symbolic links fail closed. The
    /// resource byte limit is enforced and authority is revalidated after the
    /// read.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, name, resource path, confinement, limit,
    /// cancellation, not-found or filesystem failures with stable
    /// [`SkillErrorCode`](super::SkillErrorCode) values.
    fn read_resource(
        &self,
        access: &SkillAccess,
        name: &str,
        relative: &str,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<u8>, SkillError>;
}
