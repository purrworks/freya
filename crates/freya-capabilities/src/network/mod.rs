//! Host-issued network capability adapter over a replaceable transport seam.
//!
//! This module implements the host-side network capability adapter as a
//! self-contained, replaceable boundary in `freya-capabilities`. It defines:
//!
//! - [`NetworkBackend`], the replaceable capability port that issues
//!   host-issued authority, revokes it and sends requests;
//! - [`NetworkAdapter`], the default policy adapter with explicit
//!   [`NetworkLimits`], exact host allowlists and optional deadline timer;
//! - [`NetworkAccess`] and [`NetworkHost`], a host-issued, non-forgeable
//!   authority bound to one exact app package id, app instance id and exact
//!   approved host scope;
//! - [`NetworkTransport`], the replaceable transport seam a host composition
//!   supplies for real network I/O, and [`NetworkTimer`], the deadline timer
//!   seam;
//! - [`NetworkError`] and [`NetworkErrorCode`], stable structured failures.
//!
//! # Allowlist, bound and deadline rules
//!
//! Hosts admit exact lowercase hostnames only: no scheme, port, path,
//! wildcard or subdomain matching can be represented, so a grant for one host
//! never widens to its subdomain or sibling. Every request binds an exact
//! allowlisted host, a bounded opaque payload and a deadline (an explicit
//! positive timeout up to the configured maximum, or the configured default).
//! Cancellation is checked before the transport runs and while awaiting it.
//! Responses are bounded after the transport returns; an oversized response is
//! rejected with [`NetworkErrorCode::ResponseTooLarge`].
//!
//! No HTTP, TLS or vendor transport dependency is compiled in. An adapter
//! created without a transport fails every authorized request with
//! [`NetworkErrorCode::TransportUnavailable`]; a transport that does not
//! enforce deadlines itself requires a configured [`NetworkTimer`], otherwise
//! the call fails with [`NetworkErrorCode::TimeoutUnenforced`]. There is no
//! fallback to unconfined networking.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter defines no Lua binding,
//! no script-reachable token, host allowlist or transport. The runtime wires
//! this adapter through `Runtime::with_network_backend` and
//! `Runtime::with_capability_backends`: every `freya.network` request checks
//! the exact host-approved `capability/v1` network grant in the Host
//! Capability Broker and only then asks the backend to issue or reuse a
//! host-scoped access with the runtime-resolved app package, instance and
//! exact host. The immutable Lua `freya.network` SDK exposes one closed bounded
//! request operation and never receives a token, host allowlist or transport
//! setting. Stopping an instance calls [`NetworkBackend::stop_instance`],
//! permanently revoking its accesses; plugin unload, reload, host revocation
//! and runtime drop cancel active calls and revoke issued accesses through
//! [`NetworkBackend::revoke_access`]. A revoked access rejects every further
//! operation and an in-flight request fails closed when revocation or
//! cancellation is observed. No real network transport driver is shipped, so
//! host composition supplies the transport and timer seams and an unavailable
//! transport or deadline enforcement fails closed.

mod access;
mod adapter;
mod backend;
mod error;
mod host;
mod limits;
mod request;
mod transport;

pub use access::NetworkAccess;
pub use adapter::NetworkAdapter;
pub use backend::NetworkBackend;
pub use error::{NetworkError, NetworkErrorCode};
pub use host::NetworkHost;
pub use limits::NetworkLimits;
pub use request::{NetworkRequest, NetworkResponse};
pub use transport::{NetworkTimer, NetworkTransport, NetworkTransportCall};
