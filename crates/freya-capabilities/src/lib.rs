//! Capability adapters for the Freya host: a configurable purr-kit inference
//! provider seam, a deterministic scripted generator for tests, the
//! app-private persistent/ephemeral storage capability adapter and the
//! host-issued network, process and sandbox capability adapters.
//!
//! # App-private storage adapter
//!
//! [`storage`] provides the self-contained storage capability adapter:
//! [`StorageBackend`] is the replaceable synchronous storage port and
//! [`FileStorageBackend`] is the default file-backed implementation opened with
//! a configured root and [`StorageLimits`]. A [`StorageAccess`] is a
//! host-issued, non-forgeable authority bound to one exact app package id, app
//! instance id and `app` or `instance` [`StorageScope`]; app scope is
//! persistent across reopen, instance scope is ephemeral and isolated per
//! instance, paths stay confined under the root with traversal and symlink
//! rejection, writes are atomic with bounded per-namespace quotas and
//! persisted records validate fail-closed. Failures use stable
//! [`StorageErrorCode`] values.
//!
//! Capability authority stays host-owned: the adapter defines no Lua binding
//! and no script-reachable namespace, root, access token or filesystem path.
//! The runtime wires this adapter through `Runtime::with_storage_backend`:
//! every `freya.storage` call checks the Host Capability Broker for the exact
//! `capability/v1` storage grant, reuses or issues host-only access, and calls
//! [`StorageBackend::revoke_access`] and [`StorageBackend::stop_instance`] on
//! plugin unload/reload, activation rollback, instance stop/abort or dropped
//! start, host capability revocation and runtime drop. The Lua `freya.storage`
//! SDK exposes only immutable `app` and `instance` scope tables with bounded
//! raw-byte operations and never a path, root, namespace or access token.
//!
//! # Host-issued network and process adapters
//!
//! [`network`] provides the self-contained network capability adapter:
//! [`NetworkBackend`] is the replaceable capability port and [`NetworkAdapter`]
//! enforces host-issued [`NetworkAccess`] authority bound to one exact app
//! package id, app instance id and exact approved [`NetworkHost`] allowlist
//! (no scheme, port, path, wildcard or subdomain matching). Requests are
//! bounded by [`NetworkLimits`], deadlines and host cancellation, and an
//! explicit [`NetworkTransport`] seam runs the actual I/O. No HTTP/TLS or
//! vendor transport dependency is compiled in: an adapter without a transport
//! fails closed with `NETWORK_TRANSPORT_UNAVAILABLE`, and a transport that
//! cannot enforce a configured deadline requires a [`NetworkTimer`] or fails
//! with `NETWORK_TIMEOUT_UNENFORCED`. There is no unconfined fallback.
//!
//! [`process`] provides the self-contained process capability adapter:
//! [`ProcessBackend`] is the replaceable capability port and [`ProcessAdapter`]
//! enforces host-issued [`ProcessAccess`] authority bound to one exact app
//! package id, app instance id and approved program-key scope within a closed
//! host-configured [`ProcessPolicy`]. It rejects empty or unsafe arguments,
//! path traversal and request-supplied environment, clears the ambient child
//! environment, fixes the working directory, captures bounded stdout/stderr,
//! enforces deadlines and cancellation and deterministically kills and reaps
//! the direct child through the default [`CommandProcessRunner`]. The reported
//! boundary is [`ProcessSandbox::HostPolicyOnly`]: OS process, filesystem,
//! network and descendant isolation are not enforced, and a request requiring
//! [`ProcessSandbox::OsIsolation`] fails closed with
//! `PROCESS_SANDBOX_UNAVAILABLE` instead of running unconfined.
//!
//! Network and process authority tokens, policy and error codes are plain
//! host-owned data with stable `NETWORK_*` and `PROCESS_*` codes. Neither
//! adapter exposes a Lua binding or script-reachable token, allowlist,
//! executable path, environment or runner. The runtime wires both adapters
//! through `Runtime::with_network_backend`, `Runtime::with_process_backend`
//! and `Runtime::with_capability_backends`: every `freya.network` request and
//! `freya.process` run checks the exact host-approved `capability/v1` grant
//! before access issuance, reuses or issues the scoped access, maps adapter
//! failures to structured runtime and Lua host codes without forwarding
//! backend messages, and revokes accesses and active calls on unload, reload,
//! stop/abort, host revocation and runtime drop. The Lua SDKs never receive a
//! token, executable path, environment or transport setting. No real network
//! transport driver and no real OS process sandbox backend are shipped, so
//! host composition supplies approved backends, transports, timers and
//! runners and unavailable enforcement fails closed.
//!
//! # Host-issued sandbox capability adapter
//!
//! [`sandbox`] provides the self-contained sandbox capability adapter over a
//! replaceable [`SandboxEnforcer`] execution seam: [`SandboxBackend`] is the
//! replaceable capability port and [`SandboxAdapter`] enforces host-issued
//! [`SandboxAccess`] authority bound to one exact app package id, app instance
//! id and approved program, filesystem read/write scope and exact
//! [`NetworkHost`] allowlists within a closed versioned [`SandboxPolicy`] and
//! [`SandboxLimits`]. Relative, traversal, root-only, wildcard and control-byte
//! paths, duplicate or oversized allowlists and out-of-policy issuance are
//! rejected fail-closed; request resources can only narrow the issued access.
//!
//! [`SandboxEnforcement`] distinguishes the host-policy-only boundary from OS
//! isolation, and [`SandboxRequest`] requires [`SandboxEnforcement::OsIsolation`]
//! by default until a caller explicitly opts into host policy. An adapter with
//! no configured [`SandboxEnforcer`] fails every execution closed with
//! `SANDBOX_UNAVAILABLE`, and an enforcer that guarantees a weaker boundary
//! than requested is rejected with `SANDBOX_ENFORCEMENT_UNSUPPORTED` before it
//! runs; there is no unconfined fallback and no downgrade. No OS-specific
//! enforcer backend is shipped. Sandbox policy, tokens, paths, hosts and
//! enforcers remain host-owned with no Lua binding; Runtime Host Capability
//! Broker approval and app-instance stop-lifecycle wiring, the Lua sandbox
//! SDK, a real OS-specific sandbox enforcer backend and Worker Sandboxed
//! realms remain later milestones. Host composition must never issue sandbox
//! access without exact matching host-approved `capability/v1` grants.
//!
//! # Host-issued skill catalog and local search adapters
//!
//! [`skills`] provides the self-contained local skill catalog adapter for
//! Agent Skills-layout directories: [`SkillBackend`] is the replaceable
//! capability port, [`SkillAdapter`] discovers bounded `SKILL.md` catalogs
//! from ordered canonical host roots with a closed dependency-free frontmatter
//! parser, and [`SkillAccess`] is host-issued non-forgeable authority bound to
//! one exact app package, app instance and exact approved root ids. Entries
//! carry bounded owned metadata and never host paths; searches use purr-kit's
//! core BM25 ranking over the name and description with bounded paging, while
//! body and relative resource reads re-check confinement and authority.
//! Revocation and instance stop are terminal and idempotent, and failures use
//! stable `SKILL_*` codes.
//!
//! [`search`] provides the self-contained host-local document search adapter:
//! [`SearchBackend`] is the replaceable asynchronous capability port,
//! [`SearchAdapter`] is the default bounded in-memory adapter over a closed
//! [`SearchPolicy`] and [`SearchLimits`], and [`SearchAccess`] is host-issued
//! non-forgeable authority bound to one exact app package, app instance and
//! exact approved collections. Collections are isolated namespaces; documents
//! and queries are validated and bounded fail-closed; ranking is deterministic
//! BM25 over the title and body with id-order tie breaking and pagination;
//! cancellation and post-operation authority revalidation are observed on
//! every call; failures use stable `SEARCH_*` codes.
//!
//! Neither adapter defines a Lua binding or script-reachable token, root id,
//! collection list, host path, runner or network transport. Runtime Host
//! Capability Broker wiring (and any `capability/v1` vocabulary extension),
//! the package skill runtime and the Lua skill/search SDKs remain later
//! milestones; host composition must issue access only after host policy
//! approves the applicable scope.
//!
//! # Inference provider adapter seam
//!
//! [`ProviderCatalog`] maps host-configured provider ids to [`ProviderAdapter`]
//! implementations and resolves a generic [`ProviderConfig`] (a
//! [`ProviderSelection`] of provider id and vendor model string plus optional
//! call deadlines) into a [`ConfiguredProvider`] holding a real
//! [`purr_kit::inference::Provider`] and the resolved
//! [`purr_kit::inference::ModelRef`]. The runtime takes that provider through
//! its existing `Runtime::new` door; no provider-specific type or policy leaks
//! into the kernel, runtime, Lua host or presentation adapter.
//!
//! Configuration stays host-owned and credential-free: [`ProviderSelection`]
//! and [`ProviderConfig`] carry the generic provider/model reference and
//! deadlines, while an adapter owns its credential, endpoint and transport
//! settings. [`ProviderCallControl`] supplies an optional cooperative
//! [`Cancellation`](freya_kernel::Cancellation) token and a [`ProviderTimer`]
//! for deadlines; a configured deadline that no adapter or timer can enforce
//! fails resolution instead of being ignored.
//!
//! Every failure uses purr-kit's structured [`purr_kit::Error`] unchanged:
//! malformed configuration is `Invalid`, an unconfigured provider or
//! unenforceable deadline is `Unsupported`, an adapter that does not serve the
//! selected model reports `UnknownModel`, and a provider call's own `ErrorKind`
//! (`Unavailable`, `Timeout`, `Cancelled`, and so on) passes through with its
//! field, message and retry delay intact.
//!
//! `purr-kit` is consumed with default features disabled, so no network vendor
//! driver (`openai`, `anthropic`, `dashscope` or `minimax`) is compiled in and
//! this crate opens no network connection. [`ScriptedProviderAdapter`] is
//! available for deterministic tests and local composition, but it is never a
//! default: a [`ProviderCatalog`] starts empty and refuses every selection
//! until an adapter is registered, so production configuration cannot silently
//! fall back to a scripted answer. A real network adapter remains pending
//! supervisor-approved purr-kit provider features and transport dependencies.

mod authority;
pub mod network;
pub mod process;
mod provider;
pub mod sandbox;
mod scripted;
pub mod search;
pub mod skills;
pub mod storage;

#[cfg(test)]
mod test_support;

pub use network::{
    NetworkAccess, NetworkAdapter, NetworkBackend, NetworkError, NetworkErrorCode, NetworkHost,
    NetworkLimits, NetworkRequest, NetworkResponse, NetworkTimer, NetworkTransport,
    NetworkTransportCall,
};
pub use process::{
    CommandProcessRunner, ProcessAccess, ProcessAdapter, ProcessBackend, ProcessError,
    ProcessErrorCode, ProcessLimits, ProcessOutput, ProcessPlan, ProcessPolicy, ProcessRequest,
    ProcessRunner, ProcessSandbox,
};
pub use provider::{
    BuiltProvider, ConfiguredProvider, ProviderAdapter, ProviderCallControl, ProviderCatalog,
    ProviderConfig, ProviderSelection, ProviderTimer, ScriptedProviderAdapter,
};
pub use sandbox::{
    SandboxAccess, SandboxAdapter, SandboxBackend, SandboxEnforcement, SandboxEnforcer,
    SandboxError, SandboxErrorCode, SandboxLimits, SandboxOutput, SandboxPath, SandboxPlan,
    SandboxPolicy, SandboxRequest, SandboxScope, SandboxVersion,
};
pub use scripted::{ScriptedGate, ScriptedGenerator};
pub use search::{
    SearchAccess, SearchAdapter, SearchBackend, SearchCollection, SearchDocument, SearchDocumentId,
    SearchError, SearchErrorCode, SearchHit, SearchLimits, SearchPolicy, SearchRequest,
};
pub use skills::{
    SkillAccess, SkillAdapter, SkillBackend, SkillEntry, SkillError, SkillErrorCode, SkillLimits,
    SkillPolicy, SkillQuery, SkillRoot,
};
pub use storage::{
    FileStorageBackend, StorageAccess, StorageBackend, StorageEntry, StorageError,
    StorageErrorCode, StorageLimits, StorageScope,
};
