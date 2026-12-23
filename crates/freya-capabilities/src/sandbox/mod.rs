//! Host-issued sandbox capability adapter over a replaceable enforcement seam.
//!
//! This module implements the host-side sandbox capability adapter as a
//! self-contained, replaceable boundary in `freya-capabilities`. It defines:
//!
//! - [`SandboxPolicy`], a closed versioned (`sandbox/v1`) host-owned policy
//!   with bounded filesystem read/write scopes, exact
//!   [`NetworkHost`](crate::network::NetworkHost) entries, a program-key
//!   executable allowlist, a fixed working directory, host-owned environment
//!   and [`SandboxLimits`];
//! - [`SandboxScope`], [`SandboxRequest`] and [`SandboxPlan`], the host-built
//!   resource scope, validated operation request and resolved read-only plan;
//! - [`SandboxEnforcement`], distinguishing the host-policy-only boundary from
//!   OS-level isolation;
//! - [`SandboxBackend`] and [`SandboxAdapter`], the replaceable capability port
//!   and default policy adapter with host-issued, non-forgeable and revocable
//!   [`SandboxAccess`] authority bound to one exact app package id, app
//!   instance id and approved resource scope;
//! - [`SandboxEnforcer`], the replaceable execution seam a host composition
//!   supplies for real confined execution;
//! - [`SandboxError`] and [`SandboxErrorCode`], stable `SANDBOX_*` failures.
//!
//! # Fail-closed boundary and no-downgrade guarantee
//!
//! Construction rejects incomplete, duplicate, oversized or unsafe policies:
//! relative, traversal, root-only, wildcard and control-byte paths are
//! rejected, network hosts use the exact
//! [`NetworkHost`](crate::network::NetworkHost) validation shared with the
//! network adapter (no scheme, port, path, wildcard or subdomain matching)
//! and program keys use the same closed lowercase identifier rules as the
//! process adapter. Access issuance rejects any program, read/write scope or
//! exact network host outside the host policy, so an issued token can only
//! narrow authority and never widen it.
//!
//! Execution validates authority, exact approved resources, argument bounds, a
//! positive deadline, required enforcement and cancellation before calling the
//! enforcer, then revalidates revocation and cancellation after it returns and
//! enforces output quotas. A request requires [`SandboxEnforcement::OsIsolation`]
//! by default; selecting [`SandboxEnforcement::HostPolicyOnly`] is an explicit
//! opt-in. An adapter with no configured [`SandboxEnforcer`] fails every
//! execution closed with [`SandboxErrorCode::SandboxUnavailable`], and an
//! enforcer that guarantees a weaker boundary than requested is rejected with
//! [`SandboxErrorCode::EnforcementUnsupported`] before it runs. No unconfined
//! fallback path exists, and this crate ships no OS-specific sandbox backend.
//!
//! The validated [`SandboxPlan`] is self-contained owned data: a host-supplied
//! enforcer may compose it with the existing process, network and storage
//! adapters or with an OS-specific confinement backend, while this module
//! keeps host policy, authority and enforcement decisions separate from
//! runtime broker state and Lua SDKs.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter defines no Lua binding,
//! no script-reachable token, policy, path, host, environment or enforcer.
//! Host composition approves matching `capability/v1` storage, network and
//! process grants in the Host Capability Broker and only then calls
//! [`SandboxBackend::issue_access`] with the runtime-resolved app package,
//! instance and approved resource scope. Stopping an instance calls
//! [`SandboxBackend::stop_instance`], permanently revoking its accesses; plugin
//! unload or reload can revoke one access through
//! [`SandboxBackend::revoke_access`]. A revoked access rejects every further
//! operation and an in-flight execution fails closed when revocation or
//! cancellation is observed after the enforcer completes. Runtime Broker and
//! app-instance stop-lifecycle wiring, the Lua sandbox SDK, a real OS-specific
//! enforcer backend and Worker Sandboxed realms remain later milestones.

mod access;
mod adapter;
mod backend;
mod enforcement;
mod enforcer;
mod error;
mod limits;
mod output;
mod path;
mod plan;
mod policy;
mod request;
mod scope;
mod version;

pub use access::SandboxAccess;
pub use adapter::SandboxAdapter;
pub use backend::SandboxBackend;
pub use enforcement::SandboxEnforcement;
pub use enforcer::SandboxEnforcer;
pub use error::{SandboxError, SandboxErrorCode};
pub use limits::SandboxLimits;
pub use output::SandboxOutput;
pub use path::SandboxPath;
pub use plan::SandboxPlan;
pub use policy::SandboxPolicy;
pub use request::SandboxRequest;
pub use scope::SandboxScope;
pub use version::SandboxVersion;
